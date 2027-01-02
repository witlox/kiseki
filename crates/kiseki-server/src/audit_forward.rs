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
//! 7. appends with the bound origin and the caller's `origin_incarnation`
//!    and `origin_seq` (0 incarnation refused in step 5).
//!
//! A keyserver (I-A7, 2026-12-22) is no voter of this group. Its record is
//! admitted instead of steps 2 and 3 by exactly one
//! `spiffe://cluster/keyserver/<id>` SAN, for [`KEYSERVER_EVENTS`] only,
//! with the origin `keyserver/<id>` and a rate of its own.
//!
//! The store side is the [`AuditForwardSink`] trait, implemented by the
//! replicated audit group; `runtime.rs` mounts the handler on every node.

use kiseki_audit::AuditText;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_common::cluster_nodes::ClusterNodes;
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

/// The event types a keyserver may record: the key lifecycle it runs, what a tenant decides
/// on a key of its own (ADR-028), and that somebody may get at the keys in its memory (I-O7).
pub const KEYSERVER_EVENTS: [AuditEventType; 4] = [
    AuditEventType::KeyRotation,
    AuditEventType::KeyDestruction,
    AuditEventType::PolicyChange,
    AuditEventType::SecurityDowngradeEnabled,
];

/// Who forwarded an event, as the leader authenticated and bound it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardOrigin {
    /// The voter the fabric id bound to; 0 for a keyserver, which is none.
    pub raft_id: u64,
    /// The authenticated fabric id (the node's host name, D32a), or
    /// `keyserver/<id>`: a host name has no `/`, so the two never meet.
    pub fabric_id: String,
}

/// Whose token bucket a forward is charged to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RateKey {
    /// A voter, by Raft id: every name that binds to it shares one bucket.
    Voter(u64),
    /// A keyserver, by its authenticated origin.
    Keyserver(String),
}

impl ForwardOrigin {
    fn rate_key(&self) -> RateKey {
        if self.raft_id == 0 {
            RateKey::Keyserver(self.fabric_id.clone())
        } else {
            RateKey::Voter(self.raft_id)
        }
    }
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
    /// Commit `event` once per `(origin, origin_incarnation, origin_seq)`.
    /// The incarnation scopes the origin's window (S3c review F3).
    async fn append_from(
        &self,
        origin: ForwardOrigin,
        origin_incarnation: u64,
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
/// caller that bound to a voter or is a keyserver, and never pruned: their
/// number is bounded by the Raft ids that have ever bound on this leader and
/// the keyserver certificates the cluster CA issued. The limiter is per
/// leader instance, so an election hands every origin a fresh burst.
#[derive(Debug, Default)]
pub struct ForwardLimiter {
    buckets: std::sync::Mutex<HashMap<RateKey, Bucket>>,
}

impl ForwardLimiter {
    /// Charge one forward to `origin` at `now`.
    pub fn admit(&self, origin: RateKey, now: Instant) -> bool {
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

/// A forwarded record's content, checked: the handler's step 5 and the
/// forwarder's pre-check share it, so a record the forwarder accepts is
/// never refused for its content, and the local path appends nothing the
/// handler would refuse (2d-3a review F2).
fn parse_forwarded(
    req: &pb::ForwardAuditEventRequest,
    raft_id: u64,
) -> Result<
    (
        AuditEventType,
        Option<OrgId>,
        kiseki_common::time::DeltaTimestamp,
    ),
    &'static str,
> {
    let event_type = event_type_from_wire(req.event_type).ok_or("unknown event type")?;
    let tenant_id = match req.tenant_id.len() {
        0 => None,
        16 => {
            let mut b = [0u8; 16];
            b.copy_from_slice(&req.tenant_id);
            Some(OrgId(uuid::Uuid::from_bytes(b)))
        }
        _ => return Err("a tenant id is empty or 16 bytes"),
    };
    if req.actor.len() > MAX_ACTOR_BYTES {
        return Err("actor too long");
    }
    if req.description.len() > MAX_DESCRIPTION_BYTES {
        return Err("description too long");
    }
    let timestamp = req
        .timestamp
        .as_ref()
        .and_then(|ts| timestamp_from_wire(ts, raft_id))
        .ok_or("a complete timestamp is required")?;
    Ok((event_type, tenant_id, timestamp))
}

/// The voter a plaintext declaration names (D39a; dev and test only, as the
/// handler never reads one in production). A `host:port` names the one
/// voter at exactly that address, so co-located nodes that share a host,
/// as the loopback harness's do, stay distinct; a bare host binds as a
/// certificate's id would (2d-3c, architect default).
fn bind_declared_origin(
    declared: &str,
    voters: &[(u64, String)],
) -> Result<u64, kiseki_transport::fabric_binding::BindError> {
    use kiseki_transport::fabric_binding::{bind_fabric_identity, BindError};
    let has_port = declared
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    if !has_port {
        return bind_fabric_identity(declared, voters, false);
    }
    let want = declared.to_ascii_lowercase();
    let matches: Vec<u64> = voters
        .iter()
        .filter(|(_, addr)| addr.to_ascii_lowercase() == want)
        .map(|(id, _)| *id)
        .collect();
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => Err(BindError::NoMatch(declared.to_owned())),
        _ => Err(BindError::Ambiguous(declared.to_owned())),
    }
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
    /// refusal of IP identities and D39a's refusal of a plaintext forward.
    /// Derive it from `Profile::from_env()?.is_production()`, which treats
    /// an unset profile as production: anything else could fail open.
    #[must_use]
    pub fn new(sink: Arc<dyn AuditForwardSink>, self_id: u64, production: bool) -> Self {
        Self {
            sink,
            self_id,
            production,
            limiter: ForwardLimiter::default(),
        }
    }

    /// Steps 1–3: the origin the caller's certificate proves, or, on a dev or
    /// test cluster without certificates, the voter it declares.
    fn bind_origin(
        &self,
        leaf: Option<&[u8]>,
        req: &pb::ForwardAuditEventRequest,
    ) -> Result<ForwardOrigin, Status> {
        use kiseki_transport::roles::{
            names_cluster_role, unique_cluster_role_id, ROLE_FABRIC, ROLE_KEYSERVER,
        };
        let denied = |why: String| Status::permission_denied(format!("ForwardAuditEvent: {why}"));
        if let Some(leaf) = leaf.filter(|l| names_cluster_role(l, ROLE_KEYSERVER)) {
            if names_cluster_role(leaf, ROLE_FABRIC) {
                return Err(denied(
                    "the certificate names both the fabric and the keyserver role".into(),
                ));
            }
            let id = unique_cluster_role_id(leaf, ROLE_KEYSERVER)
                .ok_or_else(|| denied("the certificate names no unique keyserver id".into()))?;
            if !event_type_from_wire(req.event_type).is_some_and(|t| KEYSERVER_EVENTS.contains(&t))
            {
                return Err(denied(
                    "a keyserver may record key rotation and destruction, policy changes, and who \
                     may read its memory only"
                        .into(),
                ));
            }
            return Ok(ForwardOrigin {
                raft_id: 0,
                fabric_id: format!("{ROLE_KEYSERVER}/{id}"),
            });
        }
        // 1–3: exactly one fabric id, bound to exactly one current voter.
        // The certificate's id always wins. With no certificate, D39a lets
        // a dev or test cluster declare one; production refuses.
        let (fabric_id, declared) = match leaf {
            Some(leaf) => (
                unique_cluster_role_id(leaf, ROLE_FABRIC)
                    .ok_or_else(|| denied("the certificate names no unique fabric id".into()))?,
                false,
            ),
            None if self.production => {
                return Err(denied(
                    "a plaintext forward is refused under the production profile (D39a)".into(),
                ))
            }
            None if !req.declared_origin.is_empty() => (req.declared_origin.clone(), true),
            None => {
                return Err(denied(
                    "an mTLS client certificate, or in dev/test a declared origin, is required"
                        .into(),
                ))
            }
        };
        let voters = self.sink.voters();
        let raft_id = if declared {
            bind_declared_origin(&fabric_id, &voters)
        } else {
            kiseki_transport::fabric_binding::bind_fabric_identity(
                &fabric_id,
                &voters,
                self.production,
            )
        }
        .map_err(|e| denied(e.to_string()))?;
        // A forward bound to this node is never real: the leader appends its
        // own records locally. On plaintext it would be a declaration
        // claiming the leader (2d-2 review F2).
        if raft_id == self.self_id {
            return Err(denied(
                "a forward may not be bound to the leader itself".into(),
            ));
        }
        Ok(ForwardOrigin { raft_id, fabric_id })
    }

    /// Handle one forward from the caller whose leaf certificate is `leaf`.
    ///
    /// # Errors
    /// `PERMISSION_DENIED` for a caller that is neither exactly one bound
    /// voter nor a keyserver recording a key event;
    /// `UNAVAILABLE` when not the leader or the append did not commit;
    /// `INVALID_ARGUMENT` for a malformed request; `RESOURCE_EXHAUSTED` over
    /// the origin's rate.
    pub async fn handle(
        &self,
        leaf: Option<&[u8]>,
        req: pb::ForwardAuditEventRequest,
        now: Instant,
    ) -> Result<pb::ForwardAuditEventResponse, Status> {
        let origin = self.bind_origin(leaf, &req)?;
        // 4: the leader appends; anyone else refuses, and never proxies.
        if self.sink.current_leader().await != Some(self.self_id) {
            return Err(Status::unavailable(
                "ForwardAuditEvent: this node is not the audit-group leader",
            ));
        }
        // 5: validate.
        let invalid = |why: &str| Status::invalid_argument(format!("ForwardAuditEvent: {why}"));
        // 0 is proto3's unset value: a sender that names no incarnation
        // would share one window across its boots (S3c review F3).
        if req.origin_incarnation == 0 {
            return Err(invalid("origin_incarnation is unset"));
        }
        let (event_type, tenant_id, timestamp) =
            parse_forwarded(&req, origin.raft_id).map_err(invalid)?;
        // 6: the origin's rate (D32b).
        if !self.limiter.admit(origin.rate_key(), now) {
            return Err(Status::resource_exhausted(format!(
                "ForwardAuditEvent: origin {} is over its forwarding rate",
                origin.fabric_id
            )));
        }
        // 7: append once per (origin, origin_incarnation, origin_seq).
        let event = AuditEvent {
            sequence: SequenceNumber(0),
            timestamp,
            event_type,
            tenant_id,
            // Its emitter, on the other node, made it from pieces (I-A3).
            actor: AuditText::of_record(req.actor),
            description: AuditText::of_record(req.description),
            origin_node: None,
        };
        match self
            .sink
            .append_from(origin, req.origin_incarnation, req.origin_seq, event)
            .await
        {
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

/// The audit Raft group as the forwarding handler's sink (S3c). The origin
/// key is the authenticated FQDN, never the Raft id (D39e).
#[async_trait::async_trait]
impl AuditForwardSink for kiseki_audit::raft::OpenRaftAuditStore {
    async fn current_leader(&self) -> Option<u64> {
        kiseki_audit::raft::OpenRaftAuditStore::current_leader(self).await
    }

    fn voters(&self) -> Vec<(u64, String)> {
        kiseki_audit::raft::OpenRaftAuditStore::voters(self)
    }

    async fn append_from(
        &self,
        origin: ForwardOrigin,
        origin_incarnation: u64,
        origin_seq: u64,
        event: AuditEvent,
    ) -> Result<Appended, SinkError> {
        use kiseki_audit::raft::{AppendFromError, AppendedFrom};
        match kiseki_audit::raft::OpenRaftAuditStore::append_from(
            self,
            &origin.fabric_id,
            origin_incarnation,
            origin_seq,
            event,
        )
        .await
        {
            Ok(AppendedFrom::Applied) => Ok(Appended::Applied),
            Ok(AppendedFrom::Duplicate) => Ok(Appended::Duplicate),
            Err(AppendFromError::NotLeader(_)) => Err(SinkError::NotLeader),
            Err(AppendFromError::Unavailable) => {
                Err(SinkError::Unavailable("audit group did not commit".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tonic::Code;

    /// S3c: the real audit group behind the sink keys on the FQDN and
    /// reports a retry as `Duplicate`; two origins sharing a Raft id but
    /// not an FQDN are different records.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_raft_sink_keys_on_the_fqdn() {
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(1, "n1.example.org:9103".to_owned());
        let store = kiseki_audit::raft::OpenRaftAuditStore::new(1, &peers, None)
            .await
            .expect("open");
        let sink: &dyn AuditForwardSink = &store;
        let deadline = Instant::now() + Duration::from_secs(10);
        while sink.current_leader().await != Some(1) {
            assert!(Instant::now() < deadline, "not elected");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(sink.voters(), vec![(1, "n1.example.org:9103".to_owned())]);
        let event = AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: NodeId(2),
                },
                wall: WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            event_type: AuditEventType::AdminAction,
            tenant_id: None,
            actor: "a".into(),
            description: "d".into(),
            origin_node: None,
        };
        let o = |fqdn: &str| ForwardOrigin {
            raft_id: 2,
            fabric_id: fqdn.into(),
        };
        assert_eq!(
            sink.append_from(o("n2.example.org"), 1, 5, event.clone())
                .await,
            Ok(Appended::Applied)
        );
        assert_eq!(
            sink.append_from(o("n2.example.org"), 1, 5, event.clone())
                .await,
            Ok(Appended::Duplicate)
        );
        assert_eq!(
            sink.append_from(o("n9.example.org"), 1, 5, event.clone())
                .await,
            Ok(Appended::Applied),
            "the key is the FQDN, not the Raft id"
        );
        assert_eq!(
            sink.append_from(o("n2.example.org"), 2, 5, event.clone())
                .await,
            Ok(Appended::Applied),
            "a re-imaged node (new incarnation) is not a retry (S3c review F3)"
        );
        let q = kiseki_audit::store::AuditQuery {
            tenant_id: None,
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        };
        let origins: Vec<_> = store.query(&q).into_iter().map(|e| e.origin_node).collect();
        assert_eq!(
            origins,
            vec![
                Some("n2.example.org".into()),
                Some("n9.example.org".into()),
                Some("n2.example.org".into())
            ]
        );
    }

    struct FakeSink {
        leader: Option<u64>,
        voters: Vec<(u64, String)>,
        log: std::sync::Mutex<Vec<(ForwardOrigin, u64, AuditEvent)>>,
        incarnations: std::sync::Mutex<Vec<u64>>,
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
                incarnations: std::sync::Mutex::new(Vec::new()),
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
            origin_incarnation: u64,
            origin_seq: u64,
            event: AuditEvent,
        ) -> Result<Appended, SinkError> {
            if let Some(e) = &self.fail {
                return Err(e.clone());
            }
            self.incarnations.lock().unwrap().push(origin_incarnation);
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
            declared_origin: String::new(),
            origin_incarnation: 1,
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
            .filter(|_| limiter.admit(RateKey::Voter(7), t0))
            .count();
        assert_eq!(burst as u64, FORWARD_BURST);
        // 10 ms at 1000/s refills 10 tokens, and no more.
        let t1 = t0 + Duration::from_millis(10);
        let refilled = (0..50)
            .filter(|_| limiter.admit(RateKey::Voter(7), t1))
            .count();
        assert_eq!(refilled, 10);
        // A long pause refills to the burst, not beyond it.
        let t2 = t1 + Duration::from_secs(3600);
        let capped = (0..FORWARD_BURST + 10)
            .filter(|_| limiter.admit(RateKey::Voter(7), t2))
            .count();
        assert_eq!(capped as u64, FORWARD_BURST);
        // Origins do not share a bucket.
        assert!(limiter.admit(RateKey::Voter(8), t2));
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
        assert_eq!(
            *sink.incarnations.lock().unwrap(),
            vec![1, 1],
            "the request's incarnation reaches the sink"
        );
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
        while limiter.admit(RateKey::Voter(7), t0) {}
        let t1 = t0 + Duration::from_secs(1);
        let mut admitted = 0;
        for _ in 0..20 {
            admitted += (0..2000)
                .filter(|_| limiter.admit(RateKey::Voter(7), t1))
                .count();
            admitted += usize::from(limiter.admit(RateKey::Voter(7), t0));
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

    /// 2d-3c: co-located dev nodes share a host, as the loopback harness's
    /// do. A declared `host:port` binds the one voter at that address; the
    /// bare shared host is ambiguous and refused. A certificate's id never
    /// binds by address.
    #[tokio::test]
    async fn a_declared_address_binds_co_located_voters() {
        let now = Instant::now();
        let mut fake = FakeSink::new(Some(1));
        fake.voters = (1..=3).map(|n| (n, format!("127.0.0.1:930{n}"))).collect();
        let (sink, h) = handler(fake, false);
        let declared = |origin: &str, seq| pb::ForwardAuditEventRequest {
            declared_origin: origin.into(),
            ..request(seq)
        };
        assert!(
            h.handle(None, declared("127.0.0.1:9302", 1), now)
                .await
                .unwrap()
                .applied
        );
        assert_eq!(sink.log.lock().unwrap()[0].0.raft_id, 2);
        for bad in ["127.0.0.1", "127.0.0.1:9309"] {
            let err = h.handle(None, declared(bad, 2), now).await.unwrap_err();
            assert_eq!(err.code(), Code::PermissionDenied, "{bad}");
        }
    }

    /// D39a: with no certificate, a dev or test leader binds the declared
    /// origin like a certificate's id; production refuses, naming the rule.
    /// A certificate always wins over a declaration.
    #[tokio::test]
    async fn a_declared_origin_binds_only_on_plaintext_outside_production() {
        let now = Instant::now();
        let declared = |origin: &str, seq| pb::ForwardAuditEventRequest {
            declared_origin: origin.into(),
            ..request(seq)
        };
        // Dev: the declaration is bound to its voter and committed.
        let (sink, dev) = handler(FakeSink::new(Some(1)), false);
        assert!(
            dev.handle(None, declared("n2.example.org", 1), now)
                .await
                .unwrap()
                .applied
        );
        // A declaration naming no voter is refused like an unbound cert.
        let err = dev
            .handle(None, declared("n9.example.org", 2), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        // No certificate and no declaration: refused.
        let err = dev.handle(None, request(3), now).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        // A certificate wins: n3's certificate declaring n2 commits as n3.
        dev.handle(
            Some(&fabric("n3.example.org")),
            declared("n2.example.org", 4),
            now,
        )
        .await
        .unwrap();
        let origins: Vec<String> = sink
            .log
            .lock()
            .unwrap()
            .iter()
            .map(|(o, _, _)| o.fabric_id.clone())
            .collect();
        assert_eq!(origins, vec!["n2.example.org", "n3.example.org"]);
        // A certificate without one fabric id is refused, however well a
        // declaration beside it would bind (review F3).
        let tenant = cert(
            &["spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1"],
            &[],
        );
        let err = dev
            .handle(Some(&tenant), declared("n2.example.org", 5), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        // A declaration claiming the leader itself is refused (review F2).
        let err = dev
            .handle(None, declared("n1.example.org", 6), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(sink.log.lock().unwrap().len(), 2);
        // Production: a plaintext forward is refused, declared or not.
        let (prod_sink, prod) = handler(FakeSink::new(Some(1)), true);
        let err = prod
            .handle(None, declared("n2.example.org", 1), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        assert!(err.message().contains("production"), "{}", err.message());
        assert!(prod_sink.log.lock().unwrap().is_empty());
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
        // S3c review F3: 0 is proto3's unset value.
        let mut r = request(1);
        r.origin_incarnation = 0;
        cases.push(("unset incarnation", r));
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
        // Validation runs before the limiter: no malformed request spent a
        // token (F3 review item 4).
        assert!(h.limiter.buckets.lock().unwrap().is_empty());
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

    fn keyserver(id: &str) -> Vec<u8> {
        cert(&[&format!("spiffe://cluster/keyserver/{id}")], &[])
    }

    fn key_event(seq: u64, t: &AuditEventType) -> pb::ForwardAuditEventRequest {
        pb::ForwardAuditEventRequest {
            event_type: event_type_to_wire(t).into(),
            ..request(seq)
        }
    }

    /// I-A7: a keyserver is no voter, so its record is admitted under its
    /// own identity, which no storage node's can equal.
    #[tokio::test]
    async fn a_keyserver_records_its_key_events_under_its_own_identity() {
        for t in KEYSERVER_EVENTS {
            let (sink, h) = handler(FakeSink::new(Some(1)), true);
            let r = h
                .handle(Some(&keyserver("ks-1")), key_event(1, &t), Instant::now())
                .await
                .unwrap();
            assert!(r.applied);
            let log = sink.log.lock().unwrap();
            assert_eq!(log[0].0.fabric_id, "keyserver/ks-1");
            assert_eq!(log[0].2.event_type, t);
        }
    }

    /// Any other event type from a keyserver is refused: its certificate
    /// must not write a data-plane record.
    #[tokio::test]
    async fn a_keyserver_may_record_key_events_only() {
        let (sink, h) = handler(FakeSink::new(Some(1)), true);
        for raw in 1..=64 {
            let Some(t) = event_type_from_wire(raw) else {
                continue;
            };
            if KEYSERVER_EVENTS.contains(&t) {
                continue;
            }
            let err = h
                .handle(Some(&keyserver("ks-1")), key_event(1, &t), Instant::now())
                .await
                .unwrap_err();
            assert_eq!(err.code(), Code::PermissionDenied, "{t:?}");
        }
        assert!(sink.log.lock().unwrap().is_empty());
    }

    /// A certificate naming both roles, or two keyservers, is ambiguous.
    #[tokio::test]
    async fn an_ambiguous_keyserver_certificate_is_refused() {
        let (_, h) = handler(FakeSink::new(Some(1)), true);
        let ks = "spiffe://cluster/keyserver/ks-1";
        for other in [
            "spiffe://cluster/fabric/n2.example.org",
            "spiffe://cluster/fabric/n9.example.org",
            // Names the fabric role with an id it does not accept.
            "spiffe://cluster/fabric/192.0.2.1",
            "spiffe://cluster/keyserver/ks-2",
        ] {
            let err = h
                .handle(
                    Some(&cert(&[ks, other], &[])),
                    key_event(1, &AuditEventType::KeyRotation),
                    Instant::now(),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code(), Code::PermissionDenied, "{other}");
        }
    }

    /// Each keyserver has its own rate, apart from every storage node's.
    #[tokio::test]
    async fn a_keyservers_rate_is_its_own() {
        let (_, h) = handler(FakeSink::new(Some(1)), true);
        let now = Instant::now();
        let rotation = |seq| key_event(seq, &AuditEventType::KeyRotation);
        for seq in 0..FORWARD_BURST {
            h.handle(Some(&keyserver("ks-1")), rotation(seq), now)
                .await
                .unwrap();
        }
        let err = h
            .handle(Some(&keyserver("ks-1")), rotation(FORWARD_BURST), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::ResourceExhausted);
        for leaf in [keyserver("ks-2"), fabric("n2.example.org")] {
            assert!(h.handle(Some(&leaf), rotation(0), now).await.is_ok());
        }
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

// --- Follower side (D38b S3e) ----------------------------------------------

/// The RPC to a leader, behind a trait so the retry policy is testable. The
/// production transport requires the server to hold the fabric role (S3e-2).
#[async_trait::async_trait]
pub trait ForwardTransport: Send + Sync {
    /// Send `req` to the node `leader`, giving up after `timeout`.
    async fn forward(
        &self,
        leader: u64,
        req: pb::ForwardAuditEventRequest,
        timeout: std::time::Duration,
    ) -> Result<pb::ForwardAuditEventResponse, Status>;
}

/// The forwarder's timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForwardTiming {
    /// How long one event may take before the audited action fails (I-A1).
    pub deadline: std::time::Duration,
    /// The longest single attempt.
    pub attempt_timeout: std::time::Duration,
    /// The pause between attempts.
    pub backoff: std::time::Duration,
}

impl Default for ForwardTiming {
    fn default() -> Self {
        Self {
            deadline: std::time::Duration::from_secs(15),
            attempt_timeout: std::time::Duration::from_secs(5),
            backoff: std::time::Duration::from_millis(50),
        }
    }
}

/// The forwarder's key window: `ORIGIN_WINDOW` as a key distance.
const KEY_WINDOW: u64 = kiseki_audit::raft::state_machine::ORIGIN_WINDOW as u64;

/// Why an event was not committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardFailure {
    /// No commit within the deadline; the last reason.
    Unavailable(String),
    /// A leader refused the event outright; retrying cannot help. An
    /// earlier attempt with the same key may still have been applied by
    /// another leader.
    Refused(String),
    /// The forwarder's own content check refused the event before any key
    /// was issued: nothing was applied (2d-3a review F2).
    Invalid(String),
}

impl From<ForwardFailure> for kiseki_audit::error::AuditError {
    fn from(_: ForwardFailure) -> Self {
        Self::Unavailable
    }
}

/// Whether a refusal from a leader is worth retrying with the same key.
/// `RESOURCE_EXHAUSTED` is: the origin is over its rate (review F4), and a
/// retry of an already-applied key may be refused for that reason too.
#[must_use]
pub fn retryable(code: tonic::Code) -> bool {
    use tonic::Code as C;
    matches!(
        code,
        C::Unavailable
            | C::ResourceExhausted
            | C::DeadlineExceeded
            | C::Aborted
            | C::Unknown
            | C::Cancelled
            | C::Internal
    )
}

/// The follower side: commits an event on the audit group, locally when this
/// node leads and by forwarding otherwise, with one origin key per event.
pub struct AuditForwarder {
    sink: Arc<dyn AuditForwardSink>,
    transport: Arc<dyn ForwardTransport>,
    origin: ForwardOrigin,
    sequence: Arc<kiseki_audit::origin::OriginSequence>,
    timing: ForwardTiming,
    /// This node's own records, appended locally while it leads, are
    /// charged at D32b's rate like any forwarded origin's (2d-1 review
    /// F4(b)), so every origin fits the dedupe window's arithmetic.
    local_limiter: ForwardLimiter,
    /// The keys issued and not yet resolved. No key is issued
    /// `ORIGIN_WINDOW` or more past the oldest of them, so the leader's
    /// dedupe window still holds every key that may be retried: a bound in
    /// keys, not time, because `commit_until_committed` has no deadline
    /// (2d-3a review F1).
    in_flight: std::sync::Mutex<std::collections::BTreeSet<u64>>,
}

/// Removes its key from the in-flight set however the commit ends,
/// cancellation included.
struct InFlight<'a> {
    set: &'a std::sync::Mutex<std::collections::BTreeSet<u64>>,
    key: u64,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        use kiseki_common::locks::LockOrDie;
        self.set
            .lock()
            .lock_or_die("audit_forward.in_flight")
            .remove(&self.key);
    }
}

impl AuditForwarder {
    /// A forwarder for this node, known to the group as `origin`.
    #[must_use]
    pub fn new(
        sink: Arc<dyn AuditForwardSink>,
        transport: Arc<dyn ForwardTransport>,
        origin: ForwardOrigin,
        sequence: Arc<kiseki_audit::origin::OriginSequence>,
        timing: ForwardTiming,
    ) -> Self {
        Self {
            sink,
            transport,
            origin,
            sequence,
            timing,
            local_limiter: ForwardLimiter::default(),
            in_flight: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }

    /// Issue the next key unless it would be `ORIGIN_WINDOW` or more past
    /// the oldest unresolved one; `Ok(None)` means wait.
    fn issue_key(&self) -> Result<Option<InFlight<'_>>, ForwardFailure> {
        use kiseki_common::locks::LockOrDie;
        let mut set = self.in_flight.lock().lock_or_die("audit_forward.in_flight");
        if let Some(&oldest) = set.first() {
            if self.sequence.peek().saturating_sub(oldest) >= KEY_WINDOW {
                return Ok(None);
            }
        }
        let key = self.sequence.next().ok_or_else(|| {
            ForwardFailure::Unavailable("this boot's origin sequence is exhausted".into())
        })?;
        set.insert(key);
        Ok(Some(InFlight {
            set: &self.in_flight,
            key,
        }))
    }

    /// Commit `event`, retrying with the same origin key until the deadline.
    ///
    /// # Errors
    /// `Unavailable` when nothing committed within the deadline (the audited
    /// action must then fail, I-A1); `Refused` when a leader refused it.
    pub async fn commit(&self, event: &AuditEvent) -> Result<Appended, ForwardFailure> {
        let deadline = tokio::time::Instant::now() + self.timing.deadline;
        self.commit_by(event, Some(deadline)).await
    }

    /// Commit `event` with no deadline: keep retrying its one key until it
    /// commits, a refusal included (logged, then retried after an attempt
    /// timeout, since the group may be reconfigured). For a record nobody
    /// waits on, which D32b says is never dropped. Never re-keyed: a fresh
    /// key after an unknown outcome could apply twice (S3e F7(d)). Dropping
    /// the future abandons it.
    ///
    /// # Errors
    /// Only `Unavailable` when this boot's origin sequence is exhausted.
    pub async fn commit_until_committed(
        &self,
        event: &AuditEvent,
    ) -> Result<Appended, ForwardFailure> {
        self.commit_by(event, None).await
    }

    // One retry loop for both classes: splitting the local and remote
    // attempts apart would hide the shared bound on every await.
    #[allow(clippy::too_many_lines)]
    async fn commit_by(
        &self,
        event: &AuditEvent,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Appended, ForwardFailure> {
        let origin_incarnation = self.sequence.incarnation();
        // The leader stamps a forwarded record's HLC node id with the bound
        // origin (handler step 5); the local path does the same, so the
        // record does not depend on which node led (found by the S3e
        // three-node test).
        let mut event = event.clone();
        event.timestamp.hlc.node_id = NodeId(self.origin.raft_id);
        let event = &event;
        let request = pb::ForwardAuditEventRequest {
            // Set by a plaintext transport only (D39a).
            declared_origin: String::new(),
            origin_seq: 0,
            origin_incarnation,
            event_type: event_type_to_wire(&event.event_type).into(),
            tenant_id: event
                .tenant_id
                .map(|t| t.0.as_bytes().to_vec())
                .unwrap_or_default(),
            actor: event.actor.to_string(),
            description: event.description.to_string(),
            timestamp: Some(timestamp_to_wire(&event.timestamp)),
        };
        // A record the handler would refuse for its content is refused
        // here, before any key: nothing was applied, so the caller may
        // record a substitute (2d-3a review F2).
        parse_forwarded(&request, self.origin.raft_id)
            .map_err(|why| ForwardFailure::Invalid(format!("invalid record: {why}")))?;
        // One key per event, the same on every attempt: a retry of an
        // applied event is a duplicate, never a second record. Wait while
        // the key window is full.
        let key = loop {
            if let Some(key) = self.issue_key()? {
                break key;
            }
            if deadline.is_some_and(|d| d <= tokio::time::Instant::now()) {
                return Err(ForwardFailure::Unavailable(
                    "audit key window full: an older record is unresolved".into(),
                ));
            }
            tokio::time::sleep(self.timing.backoff).await;
        };
        let origin_seq = key.key;
        let mut request = request;
        request.origin_seq = origin_seq;
        let mut last = String::from("no audit-group leader");
        loop {
            // With no deadline every await is bounded by one attempt.
            let remaining = match deadline {
                Some(d) => {
                    let r = d.saturating_duration_since(tokio::time::Instant::now());
                    if r.is_zero() {
                        return Err(ForwardFailure::Unavailable(last));
                    }
                    r
                }
                None => self.timing.attempt_timeout,
            };
            let mut pause = self.timing.backoff;
            // Every await is bounded by what remains (review F1, F2): a sink
            // or transport that never answers must fail the action, not hang it.
            match tokio::time::timeout(remaining, self.sink.current_leader()).await {
                Err(_) => last = "audit-group leader lookup timed out".into(),
                Ok(Some(leader)) if leader == self.origin.raft_id => {
                    if self
                        .local_limiter
                        .admit(self.origin.rate_key(), std::time::Instant::now())
                    {
                        let append = self.sink.append_from(
                            self.origin.clone(),
                            origin_incarnation,
                            origin_seq,
                            event.clone(),
                        );
                        match tokio::time::timeout(remaining, append)
                            .await
                            .unwrap_or_else(|_| {
                                Err(SinkError::Unavailable("local append timed out".into()))
                            }) {
                            Ok(appended) => return Ok(appended),
                            Err(SinkError::NotLeader) => last = "leadership moved".into(),
                            Err(SinkError::Unavailable(why)) => last = why,
                        }
                    } else {
                        last = "this node's own audit rate is exhausted (D32b)".into();
                    }
                }
                Ok(Some(leader)) => {
                    let attempt = remaining.min(self.timing.attempt_timeout);
                    let call = self.transport.forward(leader, request.clone(), attempt);
                    match tokio::time::timeout(attempt, call)
                        .await
                        .unwrap_or_else(|_| {
                            Err(Status::deadline_exceeded(
                                "attempt timed out (connect or call)",
                            ))
                        }) {
                        Ok(r) if r.applied => return Ok(Appended::Applied),
                        Ok(_) => return Ok(Appended::Duplicate),
                        Err(status) if retryable(status.code()) => {
                            last = format!("leader {leader}: {}", status.message());
                        }
                        Err(status) => {
                            let why = format!(
                                "leader {leader}: {:?}: {}",
                                status.code(),
                                status.message()
                            );
                            // A content refusal is about this record, not
                            // this node: with no deadline it ends the retry
                            // too, or it would block every later record
                            // (2d-3b review F1). Node-class refusals keep
                            // retrying: every record would be refused.
                            if deadline.is_some() || status.code() == tonic::Code::InvalidArgument {
                                return Err(ForwardFailure::Refused(why));
                            }
                            tracing::error!(
                                origin_seq,
                                reason = %why,
                                "audit record refused; retrying the same key"
                            );
                            last = why;
                            pause = self.timing.attempt_timeout;
                        }
                    }
                }
                Ok(None) => last = "no audit-group leader".into(),
            }
            if let Some(d) = deadline {
                pause = pause.min(d.saturating_duration_since(tokio::time::Instant::now()));
            }
            tokio::time::sleep(pause).await;
        }
    }
}

#[cfg(test)]
mod forwarder_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;
    use tonic::Code;

    struct ScriptedSink {
        leaders: Mutex<VecDeque<Option<u64>>>,
        local: Mutex<VecDeque<Result<Appended, SinkError>>>,
        appended: Mutex<Vec<(ForwardOrigin, u64, AuditEvent)>>,
        incarnations: Mutex<Vec<u64>>,
    }

    impl ScriptedSink {
        fn new(leaders: &[Option<u64>]) -> Self {
            Self {
                leaders: Mutex::new(leaders.iter().copied().collect()),
                local: Mutex::new(VecDeque::new()),
                appended: Mutex::new(Vec::new()),
                incarnations: Mutex::new(Vec::new()),
            }
        }
    }

    /// Pop the next scripted value; the last one repeats.
    fn next<T: Clone>(q: &Mutex<VecDeque<T>>, fallback: T) -> T {
        let mut q = q.lock().unwrap();
        if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap_or(fallback)
        }
    }

    #[async_trait::async_trait]
    impl AuditForwardSink for ScriptedSink {
        async fn current_leader(&self) -> Option<u64> {
            next(&self.leaders, None)
        }
        fn voters(&self) -> Vec<(u64, String)> {
            Vec::new()
        }
        async fn append_from(
            &self,
            origin: ForwardOrigin,
            origin_incarnation: u64,
            origin_seq: u64,
            event: AuditEvent,
        ) -> Result<Appended, SinkError> {
            let r = next(&self.local, Ok(Appended::Applied));
            if r.is_ok() {
                self.incarnations.lock().unwrap().push(origin_incarnation);
                self.appended
                    .lock()
                    .unwrap()
                    .push((origin, origin_seq, event));
            }
            r
        }
    }

    struct ScriptedTransport {
        results: Mutex<VecDeque<Result<bool, Code>>>,
        calls: Mutex<Vec<(u64, pb::ForwardAuditEventRequest, Duration)>>,
    }

    impl ScriptedTransport {
        fn new(results: &[Result<bool, Code>]) -> Self {
            Self {
                results: Mutex::new(results.iter().copied().collect()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl ForwardTransport for ScriptedTransport {
        async fn forward(
            &self,
            leader: u64,
            req: pb::ForwardAuditEventRequest,
            timeout: Duration,
        ) -> Result<pb::ForwardAuditEventResponse, Status> {
            self.calls.lock().unwrap().push((leader, req, timeout));
            next(&self.results, Ok(true))
                .map(|applied| pb::ForwardAuditEventResponse { applied })
                .map_err(|code| Status::new(code, "scripted"))
        }
    }

    fn timing() -> ForwardTiming {
        ForwardTiming {
            deadline: Duration::from_millis(300),
            attempt_timeout: Duration::from_millis(100),
            backoff: Duration::from_millis(5),
        }
    }

    fn event() -> AuditEvent {
        AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 7,
                    logical: 2,
                    node_id: NodeId(3),
                },
                wall: WallTime {
                    millis_since_epoch: 7,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ptp,
            },
            event_type: AuditEventType::DataDelete,
            tenant_id: Some(OrgId(uuid::Uuid::from_bytes([
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
            ]))),
            actor: "tenant-x".into(),
            description: "deleted".into(),
            origin_node: None,
        }
    }

    fn forwarder(
        sink: ScriptedSink,
        transport: ScriptedTransport,
    ) -> (
        Arc<ScriptedSink>,
        Arc<ScriptedTransport>,
        AuditForwarder,
        Arc<kiseki_audit::origin::OriginSequence>,
    ) {
        let seq = Arc::new(kiseki_audit::origin::OriginSequence::new());
        let sink = Arc::new(sink);
        let transport = Arc::new(transport);
        let origin = ForwardOrigin {
            raft_id: 3,
            fabric_id: "n3.example.org".into(),
        };
        let f = AuditForwarder::new(
            sink.clone(),
            transport.clone(),
            origin,
            seq.clone(),
            timing(),
        );
        (sink, transport, f, seq)
    }

    /// 2d-3a: with no deadline a record outlasts an outage longer than the
    /// deadline and a refusal, and every attempt carries its one key.
    #[tokio::test]
    async fn without_a_deadline_a_record_outlasts_outages_and_refusals() {
        let mut leaders = vec![None; 80]; // 80 x 5 ms backoff > the 300 ms deadline
        leaders.push(Some(1));
        let (_, transport, f, _) = forwarder(
            ScriptedSink::new(&leaders),
            ScriptedTransport::new(&[Err(Code::PermissionDenied), Ok(true)]),
        );
        let started = std::time::Instant::now();
        assert_eq!(
            f.commit_until_committed(&event()).await,
            Ok(Appended::Applied)
        );
        assert!(started.elapsed() > timing().deadline);
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "refused once, then committed");
        assert!(calls
            .iter()
            .all(|(_, r, _)| r.origin_seq == calls[0].1.origin_seq
                && r.origin_incarnation == calls[0].1.origin_incarnation));
    }

    /// With no deadline a leader's content refusal ends the retry: it is
    /// about this record, and retrying it would block every later one
    /// (2d-3b review F1).
    #[tokio::test]
    async fn without_a_deadline_a_content_refusal_ends_the_retry() {
        let (_, transport, f, _) = forwarder(
            ScriptedSink::new(&[Some(1)]),
            ScriptedTransport::new(&[Err(Code::InvalidArgument), Ok(true)]),
        );
        assert!(matches!(
            f.commit_until_committed(&event()).await,
            Err(ForwardFailure::Refused(_))
        ));
        assert_eq!(transport.calls.lock().unwrap().len(), 1);
    }

    /// With no deadline a refusal is retried after one attempt timeout, not
    /// at the backoff (review F4, M2).
    #[tokio::test]
    async fn without_a_deadline_a_refusal_pauses_one_attempt() {
        let (_, transport, f, _) = forwarder(
            ScriptedSink::new(&[Some(1)]),
            ScriptedTransport::new(&[Err(Code::PermissionDenied), Ok(true)]),
        );
        let started = std::time::Instant::now();
        assert_eq!(
            f.commit_until_committed(&event()).await,
            Ok(Appended::Applied)
        );
        assert!(started.elapsed() >= timing().attempt_timeout);
        assert_eq!(transport.calls.lock().unwrap().len(), 2);
    }

    /// 2d-3a review F1: no key is issued `ORIGIN_WINDOW` or more past the
    /// oldest unresolved one. A deadline commit fails closed; a commit with
    /// no deadline waits, and proceeds once the old key resolves.
    #[tokio::test]
    async fn no_key_is_issued_a_window_past_the_oldest_unresolved() {
        use kiseki_common::locks::LockOrDie;
        let (sink, _, f, seq) =
            forwarder(ScriptedSink::new(&[Some(3)]), ScriptedTransport::new(&[]));
        let oldest = seq.next().unwrap();
        f.in_flight.lock().lock_or_die("t").insert(oldest);
        while seq.peek() - oldest < KEY_WINDOW {
            seq.next().unwrap();
        }
        let before = seq.peek();
        match f.commit(&event()).await {
            Err(ForwardFailure::Unavailable(why)) => assert!(why.contains("window"), "{why}"),
            other => panic!("expected a full window, got {other:?}"),
        }
        assert_eq!(seq.peek(), before, "no key was issued");
        assert!(sink.appended.lock().unwrap().is_empty());
        // Once the old key resolves, the waiting record takes the next key.
        let ev = event();
        let (r, ()) = tokio::join!(f.commit_until_committed(&ev), async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(sink.appended.lock().unwrap().is_empty(), "it waited");
            f.in_flight.lock().lock_or_die("t").remove(&oldest);
        });
        assert_eq!(r, Ok(Appended::Applied));
        assert_eq!(sink.appended.lock().unwrap()[0].1, before);
        assert!(
            f.in_flight.lock().lock_or_die("t").is_empty(),
            "resolved keys leave"
        );
    }

    /// A key leaves the in-flight set however its commit ends: a deadline
    /// failure and a dropped future included.
    #[tokio::test]
    async fn an_abandoned_key_leaves_the_window() {
        use kiseki_common::locks::LockOrDie;
        let (_, _, f, _) = forwarder(
            ScriptedSink::new(&[Some(1)]),
            ScriptedTransport::new(&[Err(Code::Unavailable)]),
        );
        assert!(f.commit(&event()).await.is_err());
        assert!(f.in_flight.lock().lock_or_die("t").is_empty());
        let r = tokio::time::timeout(
            Duration::from_millis(30),
            f.commit_until_committed(&event()),
        )
        .await;
        assert!(r.is_err(), "still retrying when dropped");
        assert!(f.in_flight.lock().lock_or_die("t").is_empty());
    }

    /// 2d-3a review F2: a record the handler would refuse for its content is
    /// refused before any key is issued, on either path, so the caller may
    /// record a substitute. The local path appends nothing the handler
    /// would refuse.
    #[tokio::test]
    async fn an_invalid_record_is_refused_before_a_key() {
        let (sink, transport, f, seq) =
            forwarder(ScriptedSink::new(&[Some(3)]), ScriptedTransport::new(&[]));
        let mut ev = event();
        ev.description = AuditText::of_record("x".repeat(MAX_DESCRIPTION_BYTES + 1));
        let before = seq.peek();
        for r in [f.commit(&ev).await, f.commit_until_committed(&ev).await] {
            match r {
                Err(ForwardFailure::Invalid(why)) => assert!(why.contains("description"), "{why}"),
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
        assert_eq!(seq.peek(), before);
        assert!(sink.appended.lock().unwrap().is_empty());
        assert!(transport.calls.lock().unwrap().is_empty());
    }

    /// With no deadline, a leader lookup that never answers is abandoned
    /// after one attempt and retried, never returned as an error and never
    /// hung on (review F4, M3/M4).
    #[tokio::test]
    async fn without_a_deadline_a_hung_lookup_is_retried() {
        struct HangsOnce(std::sync::atomic::AtomicBool, ScriptedSink);
        #[async_trait::async_trait]
        impl AuditForwardSink for HangsOnce {
            async fn current_leader(&self) -> Option<u64> {
                if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                Some(3)
            }
            fn voters(&self) -> Vec<(u64, String)> {
                Vec::new()
            }
            async fn append_from(
                &self,
                origin: ForwardOrigin,
                inc: u64,
                seq: u64,
                event: AuditEvent,
            ) -> Result<Appended, SinkError> {
                self.1.append_from(origin, inc, seq, event).await
            }
        }
        let f = AuditForwarder::new(
            Arc::new(HangsOnce(
                std::sync::atomic::AtomicBool::new(false),
                ScriptedSink::new(&[]),
            )),
            Arc::new(ScriptedTransport::new(&[])),
            ForwardOrigin {
                raft_id: 3,
                fabric_id: "n3.example.org".into(),
            },
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            timing(),
        );
        let r = tokio::time::timeout(Duration::from_secs(5), f.commit_until_committed(&event()))
            .await
            .expect("bounded by one attempt");
        assert_eq!(r, Ok(Appended::Applied));
    }

    /// 2d-3a review F3: exhaustion of the leader's own rate is retried, and
    /// the record commits once a token refills.
    #[tokio::test]
    async fn the_leaders_own_rate_exhaustion_is_retried() {
        let (sink, _, f, _) = forwarder(ScriptedSink::new(&[Some(3)]), ScriptedTransport::new(&[]));
        // Empty now, refilling 20 ms from now: the first attempt is refused.
        let soon = Instant::now() + std::time::Duration::from_millis(20);
        while f.local_limiter.admit(RateKey::Voter(3), soon) {}
        assert_eq!(f.commit(&event()).await, Ok(Appended::Applied));
        assert_eq!(sink.appended.lock().unwrap().len(), 1);
    }

    /// 2d-3a: the leader's own records are charged at D32b's rate like a
    /// forwarded origin's (2d-1 review F4(b)).
    #[tokio::test]
    async fn the_leaders_own_records_are_rate_limited() {
        let (sink, _, f, _) = forwarder(ScriptedSink::new(&[Some(3)]), ScriptedTransport::new(&[]));
        // Spend the whole burst at a later instant, so nothing refills now.
        let later = Instant::now() + std::time::Duration::from_secs(3600);
        while f.local_limiter.admit(RateKey::Voter(3), later) {}
        match f.commit(&event()).await {
            Err(ForwardFailure::Unavailable(why)) => assert!(why.contains("rate"), "{why}"),
            other => panic!("expected a rate refusal, got {other:?}"),
        }
        assert!(sink.appended.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_leader_appends_locally_with_its_own_origin() {
        let (sink, transport, f, seq) =
            forwarder(ScriptedSink::new(&[Some(3)]), ScriptedTransport::new(&[]));
        // A caller's node id that differs from the origin's (some emitters
        // write NodeId(0)) is replaced, as the handler does for a forwarded
        // record (S3e review F1: a portable kill for the stamp).
        let mut ev = event();
        ev.timestamp.hlc.node_id = NodeId(0);
        assert_eq!(f.commit(&ev).await, Ok(Appended::Applied));
        assert!(transport.calls.lock().unwrap().is_empty());
        let appended = sink.appended.lock().unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(
            appended[0].0,
            ForwardOrigin {
                raft_id: 3,
                fabric_id: "n3.example.org".into()
            }
        );
        assert_eq!(
            appended[0].1, 1,
            "the value is this boot's OriginSequence's first"
        );
        assert_eq!(appended[0].2, event());
        assert_eq!(
            *sink.incarnations.lock().unwrap(),
            vec![seq.incarnation()],
            "the local append carries this boot's incarnation"
        );
    }

    #[tokio::test]
    async fn a_follower_forwards_and_retries_with_the_same_key() {
        let (sink, transport, f, seq) = forwarder(
            ScriptedSink::new(&[Some(1)]),
            ScriptedTransport::new(&[
                Err(Code::Unavailable),
                Err(Code::ResourceExhausted),
                Ok(false),
            ]),
        );
        // A duplicate is still a commit: an earlier attempt applied it.
        assert_eq!(f.commit(&event()).await, Ok(Appended::Duplicate));
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|(leader, _, _)| *leader == 1));
        let key = calls[0].1.origin_seq;
        assert!(
            calls.iter().all(|(_, r, _)| r.origin_seq == key),
            "one key per event"
        );
        assert!(
            calls
                .iter()
                .all(|(_, r, _)| r.origin_incarnation == seq.incarnation()),
            "the request carries this boot's incarnation"
        );
        assert!(calls.iter().all(|(_, _, t)| *t <= timing().attempt_timeout));
        let r = &calls[0].1;
        assert_eq!(r.event_type, pb::ForwardedAuditEventType::DataDelete as i32);
        assert_eq!(r.tenant_id, (0u8..16).collect::<Vec<_>>());
        assert_eq!(
            (r.actor.as_str(), r.description.as_str()),
            ("tenant-x", "deleted")
        );
        assert_eq!(r.timestamp, Some(timestamp_to_wire(&event().timestamp)));
        assert!(sink.appended.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn each_event_takes_a_fresh_key() {
        let (_, transport, f, _d) = forwarder(
            ScriptedSink::new(&[Some(1)]),
            ScriptedTransport::new(&[Ok(true)]),
        );
        f.commit(&event()).await.unwrap();
        f.commit(&event()).await.unwrap();
        let calls = transport.calls.lock().unwrap();
        assert_ne!(calls[0].1.origin_seq, calls[1].1.origin_seq);
    }

    #[tokio::test]
    async fn it_waits_for_a_leader_and_follows_leadership() {
        // No leader, then this node leads but loses it mid-append, then node 2.
        let sink = ScriptedSink::new(&[None, None, Some(3), Some(2)]);
        sink.local
            .lock()
            .unwrap()
            .push_back(Err(SinkError::NotLeader));
        let (sink, transport, f, _d) = forwarder(sink, ScriptedTransport::new(&[Ok(true)]));
        assert_eq!(f.commit(&event()).await, Ok(Appended::Applied));
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, 2);
        assert!(sink.appended.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refusal_is_final() {
        for code in [
            Code::PermissionDenied,
            Code::InvalidArgument,
            Code::FailedPrecondition,
            Code::Unimplemented,
        ] {
            let (_, transport, f, _d) = forwarder(
                ScriptedSink::new(&[Some(1)]),
                ScriptedTransport::new(&[Err(code)]),
            );
            assert!(
                matches!(f.commit(&event()).await, Err(ForwardFailure::Refused(_))),
                "{code:?}"
            );
            assert_eq!(transport.calls.lock().unwrap().len(), 1, "{code:?}");
        }
    }

    #[tokio::test]
    async fn nothing_committed_by_the_deadline_is_unavailable() {
        let (_, transport, f, _d) = forwarder(
            ScriptedSink::new(&[Some(1)]),
            ScriptedTransport::new(&[Err(Code::Unavailable)]),
        );
        // Timed from the commit, not from setup: building the forwarder
        // opens `OriginSequence`, whose fsyncs could use up the overrun
        // margin under load (failed once in a parallel run, 2026-12-21).
        let started = Instant::now();
        assert!(matches!(
            f.commit(&event()).await,
            Err(ForwardFailure::Unavailable(_))
        ));
        let elapsed = started.elapsed();
        assert!(elapsed >= timing().deadline, "gave up early: {elapsed:?}");
        assert!(
            elapsed < timing().deadline + Duration::from_millis(150),
            "overran: {elapsed:?}"
        );
        {
            let calls = transport.calls.lock().unwrap();
            assert!(calls.len() > 2, "it retried");
            // Review F3: it pauses between attempts rather than spinning.
            assert!(
                calls.len() < 120,
                "{} attempts in 300 ms: no backoff",
                calls.len()
            );
            // Near the deadline an attempt gets only what remains.
            assert!(
                calls.iter().any(|(_, _, t)| *t < timing().attempt_timeout),
                "attempts ignore the deadline"
            );
        }
        // With no leader at all, too.
        let (_, _, f, _d) = forwarder(ScriptedSink::new(&[None]), ScriptedTransport::new(&[]));
        assert!(matches!(
            f.commit(&event()).await,
            Err(ForwardFailure::Unavailable(_))
        ));
    }

    struct Hanging {
        leader: Option<u64>,
        hang_leader: bool,
    }

    #[async_trait::async_trait]
    impl AuditForwardSink for Hanging {
        async fn current_leader(&self) -> Option<u64> {
            if self.hang_leader {
                std::future::pending::<()>().await;
            }
            self.leader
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
        ) -> Result<Appended, SinkError> {
            std::future::pending().await
        }
    }

    #[async_trait::async_trait]
    impl ForwardTransport for Hanging {
        async fn forward(
            &self,
            _: u64,
            _: pb::ForwardAuditEventRequest,
            _: Duration,
        ) -> Result<pb::ForwardAuditEventResponse, Status> {
            std::future::pending().await
        }
    }

    /// Review F1/F2: nothing the forwarder awaits may outlive the deadline:
    /// a hung leader lookup, a hung local append, or a transport that never
    /// answers (a connect that stalls past the attempt timeout).
    ///
    /// On a clock that moves only when all else waits, so a loaded machine
    /// does not count.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_bounds_every_await() {
        for (name, sink, transport) in [
            (
                "leader lookup",
                Hanging {
                    leader: Some(3),
                    hang_leader: true,
                },
                false,
            ),
            (
                "local append",
                Hanging {
                    leader: Some(3),
                    hang_leader: false,
                },
                false,
            ),
            (
                "transport",
                Hanging {
                    leader: Some(1),
                    hang_leader: false,
                },
                true,
            ),
        ] {
            let seq = Arc::new(kiseki_audit::origin::OriginSequence::new());
            let t: Arc<dyn ForwardTransport> = if transport {
                Arc::new(Hanging {
                    leader: None,
                    hang_leader: false,
                })
            } else {
                Arc::new(ScriptedTransport::new(&[]))
            };
            let origin = ForwardOrigin {
                raft_id: 3,
                fabric_id: "n3.example.org".into(),
            };
            let f = AuditForwarder::new(Arc::new(sink), t, origin, seq, timing());
            let started = tokio::time::Instant::now();
            let r = tokio::time::timeout(Duration::from_secs(3), f.commit(&event())).await;
            let r = r.unwrap_or_else(|_| panic!("{name}: commit outlived its deadline"));
            assert!(
                matches!(r, Err(ForwardFailure::Unavailable(_))),
                "{name}: {r:?}"
            );
            assert!(
                started.elapsed() < timing().deadline + Duration::from_millis(150),
                "{name}"
            );
        }
    }

    #[test]
    fn retry_classes() {
        // Review F3/F4: a connect timeout surfaces as UNKNOWN, a client-side
        // grpc-timeout as CANCELLED, and an h2 reset as INTERNAL.
        for c in [
            Code::Unavailable,
            Code::ResourceExhausted,
            Code::DeadlineExceeded,
            Code::Aborted,
            Code::Unknown,
            Code::Cancelled,
            Code::Internal,
        ] {
            assert!(retryable(c), "{c:?}");
        }
        for c in [
            Code::PermissionDenied,
            Code::InvalidArgument,
            Code::FailedPrecondition,
            Code::Unimplemented,
            Code::Unauthenticated,
        ] {
            assert!(!retryable(c), "{c:?}");
        }
    }
}

/// The production transport (D38b S3e-2): `ForwardAuditEvent` over mTLS to
/// the leader's management address, refusing any server whose certificate
/// lacks the fabric role. `open_admin_channel` checks only the host name, so
/// any CA-signed certificate at the leader's address could acknowledge a
/// record that was never committed (I-A1); this connector cannot.
pub struct GrpcForwardTransport {
    /// Where the leader is, whoever it is.
    nodes: ClusterNodes,
    /// `None` on a plaintext dev/test cluster (D39a).
    connector: Option<tokio_rustls::TlsConnector>,
    /// Sent as `declared_origin` on plaintext only: over mTLS the
    /// certificate is the origin.
    declared_origin: Option<String>,
    /// By address: a node that is elsewhere by now is connected to anew.
    channels: tokio::sync::Mutex<
        HashMap<
            String,
            pb::storage_admin_service_client::StorageAdminServiceClient<tonic::transport::Channel>,
        >,
    >,
}

impl GrpcForwardTransport {
    /// A transport to `nodes` (at their management addresses, see
    /// `config::admin_forward_peers`), presenting this node's certificate.
    ///
    /// # Errors
    /// The TLS material does not parse, or an address does not.
    pub fn new(
        nodes: ClusterNodes,
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<Self, String> {
        let mut tls = kiseki_transport::config::TlsConfig::client_config_requiring_server_role(
            ca_pem,
            cert_pem,
            key_pem,
            kiseki_transport::roles::ROLE_FABRIC,
        )
        .map_err(|e| e.to_string())?;
        tls.alpn_protocols = vec![b"h2".to_vec()];
        // A malformed address is a configuration error now, not 15 s of
        // retries per event later (review F5).
        check_addresses(&nodes)?;
        Ok(Self {
            nodes,
            connector: Some(tokio_rustls::TlsConnector::from(Arc::new(tls))),
            declared_origin: None,
            channels: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    /// A plaintext transport for a dev or test cluster without TLS (D39a):
    /// every request declares `fabric_id` as its origin. A production
    /// leader refuses these calls.
    ///
    /// # Errors
    /// A malformed peer address.
    pub fn plaintext(nodes: ClusterNodes, fabric_id: String) -> Result<Self, String> {
        check_addresses(&nodes)?;
        Ok(Self {
            nodes,
            connector: None,
            declared_origin: Some(fabric_id),
            channels: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    fn channel(
        &self,
        addr: &str,
    ) -> Result<
        pb::storage_admin_service_client::StorageAdminServiceClient<tonic::transport::Channel>,
        Status,
    > {
        let name = peer_server_name(addr).map_err(Status::unavailable)?;
        let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .map_err(|e| Status::unavailable(format!("leader address {addr}: {e}")))?
            .connect_timeout(std::time::Duration::from_secs(3));
        let Some(connector) = self.connector.clone() else {
            return Ok(
                pb::storage_admin_service_client::StorageAdminServiceClient::new(
                    endpoint.connect_lazy(),
                ),
            );
        };
        let target = addr.to_owned();
        let channel = endpoint.connect_with_connector_lazy(tower::service_fn(move |_uri| {
            let (connector, name, target) = (connector.clone(), name.clone(), target.clone());
            async move {
                let tcp = tokio::net::TcpStream::connect(&target).await?;
                let tls = connector.connect(name, tcp).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
            }
        }));
        Ok(pb::storage_admin_service_client::StorageAdminServiceClient::new(channel))
    }
}

impl GrpcForwardTransport {
    /// A client of `leader`, for another internal call to it.
    ///
    /// # Errors
    /// `UNAVAILABLE` if its address is not known.
    pub(crate) async fn client(
        &self,
        leader: u64,
    ) -> Result<
        pb::storage_admin_service_client::StorageAdminServiceClient<tonic::transport::Channel>,
        Status,
    > {
        let now = self.nodes.who_can_have();
        let addr = now.get(leader).and_then(|at| at.admin.as_ref());
        let addr = addr.ok_or_else(|| {
            Status::unavailable(format!("leader {leader} has no management address"))
        })?;
        let mut channels = self.channels.lock().await;
        if let Some(c) = channels.get(addr) {
            return Ok(c.clone());
        }
        let c = self.channel(addr)?;
        channels.insert(addr.clone(), c.clone());
        Ok(c)
    }
}

/// Whether each management address can be dialed.
fn check_addresses(nodes: &ClusterNodes) -> Result<(), String> {
    for (id, at) in nodes.who_can_have().iter() {
        if let Some(addr) = &at.admin {
            peer_server_name(addr).map_err(|e| format!("peer {id}: {e}"))?;
        }
    }
    Ok(())
}

/// The TLS server name of a `host:port` (or `[v6]:port`) peer address.
fn peer_server_name(addr: &str) -> Result<rustls::pki_types::ServerName<'static>, String> {
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| format!("address {addr:?} has no port"))?;
    port.parse::<u16>()
        .map_err(|_| format!("address {addr:?} has no numeric port"))?;
    let host = match host.strip_prefix('[') {
        Some(v6) => v6
            .strip_suffix(']')
            .ok_or_else(|| format!("address {addr:?}: unclosed bracket"))?,
        None if host.contains(':') => {
            return Err(format!("address {addr:?}: bracket an IPv6 host"))
        }
        None => host,
    };
    rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|e| format!("address {addr:?}: {e}"))
}

#[async_trait::async_trait]
impl ForwardTransport for GrpcForwardTransport {
    async fn forward(
        &self,
        leader: u64,
        req: pb::ForwardAuditEventRequest,
        timeout: std::time::Duration,
    ) -> Result<pb::ForwardAuditEventResponse, Status> {
        let mut client = self.client(leader).await?;
        let mut req = req;
        if let Some(origin) = &self.declared_origin {
            req.declared_origin.clone_from(origin);
        }
        let mut request = tonic::Request::new(req);
        request.set_timeout(timeout);
        client
            .forward_audit_event(request)
            .await
            .map(tonic::Response::into_inner)
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    struct LeaderSink {
        log: Mutex<Vec<(ForwardOrigin, u64, u64)>>,
        events: Mutex<Vec<AuditEvent>>,
    }

    #[async_trait::async_trait]
    impl AuditForwardSink for LeaderSink {
        async fn current_leader(&self) -> Option<u64> {
            Some(1)
        }
        fn voters(&self) -> Vec<(u64, String)> {
            vec![
                (1, "n1.example.org:9100".into()),
                (3, "n3.example.org:9100".into()),
            ]
        }
        async fn append_from(
            &self,
            origin: ForwardOrigin,
            origin_incarnation: u64,
            origin_seq: u64,
            event: AuditEvent,
        ) -> Result<Appended, SinkError> {
            let mut log = self.log.lock().unwrap();
            let key = (origin, origin_incarnation, origin_seq);
            if log.contains(&key) {
                return Ok(Appended::Duplicate);
            }
            log.push(key);
            self.events.lock().unwrap().push(event);
            Ok(Appended::Applied)
        }
    }

    struct Pki {
        ca: String,
        issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    }

    impl Pki {
        fn new() -> Self {
            use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
            let key = KeyPair::generate().unwrap();
            let mut ca = CertificateParams::new(vec![]).unwrap();
            ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let pem = ca.self_signed(&key).unwrap().pem();
            Self {
                ca: pem,
                issuer: rcgen::Issuer::new(ca, key),
            }
        }

        /// `(cert_pem, key_pem)` with `uri` and, for a server, `localhost`.
        fn mint(&self, uri: &str, server: bool) -> (String, String) {
            self.mint_uris(&[uri], server)
        }

        /// As `mint`, with every URI in `uris` as a SAN.
        fn mint_uris(&self, uris: &[&str], server: bool) -> (String, String) {
            let key = rcgen::KeyPair::generate().unwrap();
            let names = if server {
                vec!["localhost".to_owned()]
            } else {
                vec![]
            };
            let mut p = rcgen::CertificateParams::new(names).unwrap();
            for uri in uris {
                p.subject_alt_names
                    .push(rcgen::SanType::URI((*uri).try_into().unwrap()));
            }
            (
                p.signed_by(&key, &self.issuer).unwrap().pem(),
                key.serialize_pem(),
            )
        }
    }

    /// Serve `ForwardAuditEvent` over mTLS with `server_uri` as the server's
    /// identity; returns the port and the leader's sink.
    async fn serve(pki: &Pki, server_uri: &str) -> (u16, Arc<LeaderSink>) {
        serve_as(pki, server_uri, 1).await
    }

    /// As `serve`, on the node `self_id`; node 1 leads the group.
    async fn serve_as(pki: &Pki, server_uri: &str, self_id: u64) -> (u16, Arc<LeaderSink>) {
        let (cert, key) = pki.mint(server_uri, true);
        let sc = Arc::new(
            kiseki_transport::config::TlsConfig::server_config(
                pki.ca.as_bytes(),
                cert.as_bytes(),
                key.as_bytes(),
            )
            .unwrap(),
        );
        let sink = Arc::new(LeaderSink {
            log: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        });
        let grpc = crate::storage_admin::StorageAdminGrpc::for_tests().with_audit_forward(
            Arc::new(AuditForwardHandler::new(sink.clone(), self_id, true)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(pb::storage_admin_service_server::StorageAdminServiceServer::new(grpc))
                .serve_with_incoming(kiseki_transport::grpc_tls::incoming(listener, &sc, "test")),
        );
        (port, sink)
    }

    fn request(seq: u64) -> pb::ForwardAuditEventRequest {
        pb::ForwardAuditEventRequest {
            declared_origin: String::new(),
            origin_incarnation: 1,
            origin_seq: seq,
            event_type: pb::ForwardedAuditEventType::AdminAction.into(),
            tenant_id: vec![],
            actor: "ops".into(),
            description: "x".into(),
            timestamp: Some(timestamp_to_wire(&DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: NodeId(3),
                },
                wall: WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            })),
        }
    }

    fn follower(pki: &Pki, port: u16) -> GrpcForwardTransport {
        let (cert, key) = pki.mint("spiffe://cluster/fabric/n3.example.org", false);
        GrpcForwardTransport::new(
            crate::cluster_nodes::answering([(1, format!("localhost:{port}"))]),
            pki.ca.as_bytes(),
            cert.as_bytes(),
            key.as_bytes(),
        )
        .unwrap()
    }

    /// The keyserver's own client, with a certificate for `uri`.
    fn key_audit(
        pki: &Pki,
        dir: &std::path::Path,
        uri: &str,
        ports: &[u16],
    ) -> kiseki_keymanager::key_audit::ForwardedKeyAudit {
        let (cert, key) = pki.mint(uri, false);
        let file = |name: &str, pem: &str| {
            let p = dir.join(name);
            std::fs::write(&p, pem).unwrap();
            p
        };
        kiseki_keymanager::key_audit::ForwardedKeyAudit::new(
            kiseki_keymanager::keyserver_client::KeyserverClientConfig {
                addrs: ports.iter().map(|p| format!("localhost:{p}")).collect(),
                ca_path: file("ca.pem", &pki.ca),
                cert_path: file("cert.pem", &cert),
                key_path: file("key.pem", &key),
            },
        )
        .with_deadline(Duration::from_secs(3))
    }

    fn shred_record() -> kiseki_keymanager::key_audit::KeyRecord {
        kiseki_keymanager::key_audit::KeyRecord {
            kind: kiseki_keymanager::key_audit::KeyEventKind::Destruction,
            tenant: Some(OrgId(uuid::Uuid::from_u128(7))),
            actor: "CN=alice".into(),
            description: "requested: shred".into(),
            at_ms: 1,
        }
    }

    /// I-A7: the keyserver finds the leader behind a node that is not, and
    /// commits one record there under its own identity.
    #[tokio::test]
    async fn a_keyserver_commits_its_record_on_the_leader_over_mtls() {
        use kiseki_keymanager::key_audit::KeyAudit;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (pki, dir) = (Pki::new(), tempfile::tempdir().unwrap());
        let (follower, idle) = serve_as(&pki, "spiffe://cluster/fabric/n3.example.org", 3).await;
        let (leader, sink) = serve(&pki, "spiffe://cluster/fabric/n1.example.org").await;
        let audit = key_audit(
            &pki,
            dir.path(),
            "spiffe://cluster/keyserver/ks-1",
            &[follower, leader],
        );
        audit.commit(&shred_record()).await.unwrap();
        audit.commit(&shred_record()).await.unwrap();
        assert!(idle.log.lock().unwrap().is_empty());
        let log = sink.log.lock().unwrap();
        assert_eq!(log.len(), 2, "two records, each with its own key");
        assert_eq!(log[0].0.fabric_id, "keyserver/ks-1");
        let events = sink.events.lock().unwrap();
        assert_eq!(events[0].event_type, AuditEventType::KeyDestruction);
        assert_eq!(events[0].tenant_id, shred_record().tenant);
        assert_eq!(events[0].actor, "CN=alice");
        assert_eq!(events[0].description, "requested: shred");
    }

    /// Nothing counts as recorded when the server is no storage node, or
    /// the caller no keyserver, or nobody leads.
    #[tokio::test]
    async fn a_keyservers_record_fails_unless_a_storage_node_that_leads_takes_it() {
        use kiseki_keymanager::key_audit::KeyAudit;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let (ks, node) = (
            "spiffe://cluster/keyserver/ks-1",
            "spiffe://cluster/fabric/n1.example.org",
        );
        for (server, self_id, caller) in [
            ("spiffe://cluster/keyserver/ks-9", 1, ks),
            (
                node,
                1,
                "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000007",
            ),
            (node, 3, ks),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (port, sink) = serve_as(&pki, server, self_id).await;
            let audit = key_audit(&pki, dir.path(), caller, &[port]);
            assert!(
                audit.commit(&shred_record()).await.is_err(),
                "recorded by {server} (node {self_id}) for {caller}"
            );
            assert!(sink.log.lock().unwrap().is_empty());
        }
    }

    /// Over a real mTLS connection the leader authenticates the follower,
    /// binds it to voter 3, and a retry of the same key is a duplicate.
    #[tokio::test]
    async fn a_follower_forwards_over_mtls_and_is_bound_to_its_voter() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let (port, sink) = serve(&pki, "spiffe://cluster/fabric/n1.example.org").await;
        let t = follower(&pki, port);
        // An incarnation using all 64 bits shows `fixed64` field 7 crosses
        // the wire intact (S3c review F3).
        let incarnation = 0xDEAD_BEEF_0000_0001;
        let req = || pb::ForwardAuditEventRequest {
            origin_incarnation: incarnation,
            ..request(9)
        };
        let r = t.forward(1, req(), Duration::from_secs(5)).await.unwrap();
        assert!(r.applied);
        let r = t.forward(1, req(), Duration::from_secs(5)).await.unwrap();
        assert!(!r.applied);
        assert_eq!(
            *sink.log.lock().unwrap(),
            vec![(
                ForwardOrigin {
                    raft_id: 3,
                    fabric_id: "n3.example.org".into()
                },
                incarnation,
                9
            )]
        );
        let err = t
            .forward(2, request(10), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            tonic::Code::Unavailable,
            "no address for voter 2"
        );
    }

    /// The leader was forwarded to before, and is elsewhere now. A node that came later leads.
    #[tokio::test]
    async fn a_record_goes_to_where_the_leader_is_now() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let server = "spiffe://cluster/fabric/n1.example.org";
        let (before, then) = serve(&pki, server).await;
        let (after, now) = serve(&pki, server).await;
        let t = follower(&pki, before);
        let wait = Duration::from_secs(5);
        assert!(t.forward(1, request(1), wait).await.unwrap().applied);
        let at = |ids: &[u64]| {
            let at = ids.iter().map(|id| (*id, format!("localhost:{after}")));
            crate::cluster_nodes::with(at.collect::<Vec<_>>(), |at, addr| at.admin = Some(addr))
        };
        t.nodes.replace(at(&[1, 2]));
        assert!(t.forward(1, request(2), wait).await.unwrap().applied);
        assert!(t.forward(2, request(3), wait).await.unwrap().applied);
        let seen = |sink: &LeaderSink| {
            let log = sink.log.lock().unwrap();
            log.iter().map(|(_, _, seq)| *seq).collect::<Vec<_>>()
        };
        assert_eq!((seen(&then), seen(&now)), (vec![1], vec![2, 3]));
    }

    /// Review F5: a peer address with no port, or a host that is no server
    /// name, is a configuration error at construction, not 15 s of retries.
    #[test]
    fn malformed_peer_addresses_are_refused_at_construction() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let (cert, key) = pki.mint("spiffe://cluster/fabric/n3.example.org", false);
        let build = |addr: &str| {
            GrpcForwardTransport::new(
                crate::cluster_nodes::answering([(1, addr.to_owned())]),
                pki.ca.as_bytes(),
                cert.as_bytes(),
                key.as_bytes(),
            )
        };
        for good in [
            "localhost:9100",
            "10.0.0.1:9100",
            "[::1]:9100",
            "n1.example.org:9100",
        ] {
            assert!(build(good).is_ok(), "{good}");
        }
        for bad in [
            "localhost",
            "::1",
            "n1.example.org:",
            "n1.example.org:abc",
            ":9100",
            "bad host:9100",
        ] {
            assert!(build(bad).is_err(), "{bad}");
        }
    }

    /// Only the plaintext transport declares an origin; over mTLS the
    /// certificate is the origin (review F4).
    #[test]
    fn only_the_plaintext_transport_declares() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let tls = follower(&pki, 1);
        assert_eq!(tls.declared_origin, None);
        let plain = GrpcForwardTransport::plaintext(
            crate::cluster_nodes::answering([(1, "localhost:1".into())]),
            "n3.example.org".into(),
        )
        .unwrap();
        assert_eq!(plain.declared_origin.as_deref(), Some("n3.example.org"));
    }

    /// D39a over a real plaintext connection: the plaintext transport
    /// declares its origin, a dev leader binds it, and a production leader
    /// refuses the same call.
    #[tokio::test]
    async fn a_plaintext_dev_forward_declares_its_origin() {
        for production in [false, true] {
            let sink = Arc::new(LeaderSink {
                log: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
            });
            let grpc = crate::storage_admin::StorageAdminGrpc::for_tests().with_audit_forward(
                Arc::new(AuditForwardHandler::new(sink.clone(), 1, production)),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(
                        pb::storage_admin_service_server::StorageAdminServiceServer::new(grpc),
                    )
                    .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
            );
            let t = GrpcForwardTransport::plaintext(
                crate::cluster_nodes::answering([(1, format!("localhost:{port}"))]),
                "n3.example.org".into(),
            )
            .unwrap();
            let r = t.forward(1, request(9), Duration::from_secs(5)).await;
            if production {
                let err = r.unwrap_err();
                assert_eq!(err.code(), tonic::Code::PermissionDenied);
                assert!(sink.log.lock().unwrap().is_empty());
            } else {
                assert!(r.unwrap().applied);
                assert_eq!(
                    sink.log.lock().unwrap()[0].0,
                    ForwardOrigin {
                        raft_id: 3,
                        fabric_id: "n3.example.org".into()
                    }
                );
            }
        }
    }

    /// A server at the leader's address whose certificate lacks the fabric
    /// role is refused at the handshake: it can never acknowledge a record.
    #[tokio::test]
    async fn a_server_without_the_fabric_role_cannot_acknowledge() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let (port, sink) = serve(
            &pki,
            "spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1",
        )
        .await;
        let t = follower(&pki, port);
        let err = t
            .forward(1, request(9), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            retryable(err.code()),
            "a transport failure is retried: {err:?}"
        );
        assert!(sink.log.lock().unwrap().is_empty());
    }

    /// S3e, the owed crate-level test: three real `OpenRaftAuditStore`
    /// replicas in one Raft group, each serving `ForwardAuditEvent` over
    /// mTLS. A follower's forwarder, the leader's own forwarder and a raw
    /// retry all reach the replicated log, once each, credited to the
    /// authenticated origin on every replica.
    ///
    /// The voters are `127.0.0.{1,2,3}`, distinct loopback hosts, so each
    /// certificate binds to exactly one voter. IP identities are admitted
    /// only outside production (D32a), so the handlers run as dev.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)] // one end-to-end scenario, read top to bottom
    async fn forwarding_commits_once_through_a_real_three_node_audit_group() {
        use kiseki_audit::raft::OpenRaftAuditStore;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let host = |i: u64| format!("127.0.0.{i}");
        let mut peers = std::collections::BTreeMap::new();
        for i in 1..=3u64 {
            let l = std::net::TcpListener::bind(format!("{}:0", host(i))).unwrap();
            peers.insert(i, format!("{}:{}", host(i), l.local_addr().unwrap().port()));
        }
        let mut stores = std::collections::BTreeMap::new();
        let mut raft_servers = Vec::new();
        for i in 1..=3u64 {
            let store = Arc::new(OpenRaftAuditStore::new(i, &peers, None).await.unwrap());
            raft_servers.push(store.spawn_rpc_server(peers[&i].clone()));
            stores.insert(i, store);
        }
        // gRPC, one server per node, each over mTLS with its own identity.
        let mut grpc_peers = Vec::new();
        for i in 1..=3u64 {
            let (cert, key) = pki.mint(&format!("spiffe://cluster/fabric/{}", host(i)), true);
            let sc = Arc::new(
                kiseki_transport::config::TlsConfig::server_config(
                    pki.ca.as_bytes(),
                    cert.as_bytes(),
                    key.as_bytes(),
                )
                .unwrap(),
            );
            let grpc = crate::storage_admin::StorageAdminGrpc::for_tests().with_audit_forward(
                Arc::new(AuditForwardHandler::new(stores[&i].clone(), i, false)),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            grpc_peers.push((
                i,
                format!("localhost:{}", listener.local_addr().unwrap().port()),
            ));
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(
                        pb::storage_admin_service_server::StorageAdminServiceServer::new(grpc),
                    )
                    .serve_with_incoming(kiseki_transport::grpc_tls::incoming(
                        listener, &sc, "test",
                    )),
            );
        }
        let started = std::time::Instant::now();
        let leader = loop {
            let views: Vec<Option<u64>> =
                futures::future::join_all(stores.values().map(|s| s.current_leader())).await;
            if let Some(Some(l)) = views.first() {
                if views.iter().all(|v| v == &Some(*l)) {
                    break *l;
                }
            }
            // A Raft listener that failed to bind (its port was reserved by
            // a bind-then-drop) ends its task: name that, not a timeout
            // (S3e review F2).
            assert!(
                raft_servers.iter().all(|h| !h.is_finished()),
                "a Raft listener exited, likely a port race"
            );
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "no leader: {views:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let follower_id = (1..=3u64).find(|i| *i != leader).unwrap();
        let forwarder_for = |i: u64| {
            let (cert, key) = pki.mint(&format!("spiffe://cluster/fabric/{}", host(i)), false);
            let transport = GrpcForwardTransport::new(
                crate::cluster_nodes::answering(grpc_peers.clone()),
                pki.ca.as_bytes(),
                cert.as_bytes(),
                key.as_bytes(),
            )
            .unwrap();
            AuditForwarder::new(
                stores[&i].clone(),
                Arc::new(transport),
                ForwardOrigin {
                    raft_id: i,
                    fabric_id: host(i),
                },
                Arc::new(kiseki_audit::origin::OriginSequence::new()),
                ForwardTiming::default(),
            )
        };
        let event = |actor: &str| AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: NodeId(99),
                },
                wall: WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            event_type: AuditEventType::AdminAction,
            tenant_id: None,
            actor: AuditText::of_record(actor.to_owned()),
            description: "s3e".into(),
            origin_node: None,
        };
        // A follower forwards to the leader over mTLS.
        assert_eq!(
            forwarder_for(follower_id)
                .commit(&event("from-follower"))
                .await,
            Ok(Appended::Applied)
        );
        // The leader appends locally under its own origin.
        assert_eq!(
            forwarder_for(leader).commit(&event("from-leader")).await,
            Ok(Appended::Applied)
        );
        // A raw retry of one key commits once.
        let (cert, key) = pki.mint(
            &format!("spiffe://cluster/fabric/{}", host(follower_id)),
            false,
        );
        let raw = GrpcForwardTransport::new(
            crate::cluster_nodes::answering(grpc_peers.clone()),
            pki.ca.as_bytes(),
            cert.as_bytes(),
            key.as_bytes(),
        )
        .unwrap();
        let retry = || pb::ForwardAuditEventRequest {
            origin_incarnation: 0x5EED,
            actor: "retried".into(),
            ..request(1)
        };
        let first = raw
            .forward(leader, retry(), Duration::from_secs(5))
            .await
            .unwrap();
        let second = raw
            .forward(leader, retry(), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(first.applied && !second.applied, "{first:?} {second:?}");

        let q = kiseki_audit::store::AuditQuery {
            tenant_id: None,
            from: SequenceNumber(0),
            limit: 100,
            event_type: None,
        };
        let want = vec![
            (
                "from-follower".to_owned(),
                Some(host(follower_id)),
                follower_id,
            ),
            ("from-leader".to_owned(), Some(host(leader)), leader),
            ("retried".to_owned(), Some(host(follower_id)), follower_id),
        ];
        let started = std::time::Instant::now();
        for (id, store) in &stores {
            loop {
                let got: Vec<(String, Option<String>, u64)> = store
                    .query(&q)
                    .into_iter()
                    .map(|e| {
                        (
                            e.actor.into_string(),
                            e.origin_node,
                            e.timestamp.hlc.node_id.0,
                        )
                    })
                    .collect();
                if got == want {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "replica {id}: {got:?}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    /// D41 at the handler, over real mTLS (review: a handler that ignored
    /// the certificate passed every other test). Dev profile, no control
    /// plane, so no voters: a certificate with one fabric id binds to none
    /// and is refused (`PERMISSION_DENIED`) before the control-plane check.
    /// A handler that treated it as plaintext would answer
    /// `FAILED_PRECONDITION`. Two fabric ids, or none, are refused too.
    #[tokio::test]
    async fn submit_control_command_binds_the_certificate_not_the_connection() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pki = Pki::new();
        let (cert, key) = pki.mint("spiffe://cluster/fabric/n1.example.org", true);
        let sc = Arc::new(
            kiseki_transport::config::TlsConfig::server_config(
                pki.ca.as_bytes(),
                cert.as_bytes(),
                key.as_bytes(),
            )
            .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(
                    pb::storage_admin_service_server::StorageAdminServiceServer::new(
                        crate::storage_admin::StorageAdminGrpc::for_tests(),
                    ),
                )
                .serve_with_incoming(kiseki_transport::grpc_tls::incoming(listener, &sc, "test")),
        );
        let call = |uris: Vec<&'static str>| {
            let (cert, key) = pki.mint_uris(&uris, false);
            let ca = pki.ca.clone();
            async move {
                let tls = tonic::transport::ClientTlsConfig::new()
                    .ca_certificate(tonic::transport::Certificate::from_pem(ca))
                    .identity(tonic::transport::Identity::from_pem(cert, key));
                let mut c = crate::storage_admin::open_admin_channel(
                    &format!("localhost:{port}"),
                    Some(&tls),
                )
                .await
                .unwrap();
                c.submit_control_command(pb::SubmitControlCommandRequest {
                    command_json: serde_json::to_vec(
                        &crate::cluster_control::ControlCommand::ReleaseRetentionHold {
                            hold_id: "h".into(),
                        },
                    )
                    .unwrap(),
                    wait_for_voters: false,
                })
                .await
                .expect_err("refused")
                .code()
            }
        };
        for uris in [
            vec!["spiffe://cluster/fabric/n2.example.org"],
            vec![
                "spiffe://cluster/fabric/n2.example.org",
                "spiffe://cluster/fabric/n3.example.org",
            ],
            vec!["spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000001"],
        ] {
            assert_eq!(
                call(uris.clone()).await,
                tonic::Code::PermissionDenied,
                "{uris:?}"
            );
        }
    }
}
