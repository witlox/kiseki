//! Audit log store with `AuditOps` trait.
//!
//! Per-tenant sharding (ADR-009): each tenant's events go to a
//! separate shard. System-wide events go to a system shard.
//!
//! Uses `Mutex` for interior mutability so that `AuditOps` methods
//! can take `&self` (required for Raft-backed implementations).

use std::collections::HashMap;
use std::sync::Mutex;

use kiseki_common::ids::{OrgId, SequenceNumber};

use crate::event::{AuditEvent, AuditEventType};
use kiseki_common::locks::LockOrDie;

/// Whether an event with tenant scope `event_tenant` is in a query for
/// `req_tenant`: the verified kernels decide. A tenant query (`I-A2`)
/// admits only events carrying exactly that tenant; the cluster-admin
/// query (`None`, `I-A3`) admits only system events. Every local
/// `query` and the peer merge apply this, so isolation does not rest on
/// which shard was read.
#[must_use]
pub fn in_query_scope(event_tenant: Option<OrgId>, req_tenant: Option<OrgId>) -> bool {
    let has_event_tenant = event_tenant.is_some();
    match req_tenant {
        Some(req) => {
            let (req_hi, req_lo) = req.0.as_u64_pair();
            let (event_hi, event_lo) = event_tenant.map_or((0, 0), |t| t.0.as_u64_pair());
            crate::audit_policy_kernel::include_in_tenant_export(
                has_event_tenant,
                event_hi,
                event_lo,
                req_hi,
                req_lo,
            )
        }
        None => crate::audit_policy_kernel::visible_in_cluster_admin_view(has_event_tenant),
    }
}

/// Query parameters for reading audit events.
#[derive(Clone, Debug)]
pub struct AuditQuery {
    /// Tenant to query (None = system events).
    pub tenant_id: Option<OrgId>,
    /// Start sequence (inclusive).
    pub from: SequenceNumber,
    /// Maximum number of events to return.
    pub limit: usize,
    /// Optional event type filter.
    pub event_type: Option<AuditEventType>,
}

/// Wall-clock milliseconds since the Unix epoch, or `0` if the clock is
/// before the epoch.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A `DeltaTimestamp` reading the current wall clock, for emission sites
/// that have no `AuditEvent` to stamp (ADR-057 §4).
///
/// `quality` is `Ntp` because that is what every other production site
/// asserts; nothing here measures it. See the I-T6 escalation.
#[must_use]
pub fn stamped_now() -> kiseki_common::time::DeltaTimestamp {
    let ms = now_ms();
    kiseki_common::time::DeltaTimestamp {
        hlc: kiseki_common::time::HybridLogicalClock {
            physical_ms: ms,
            logical: 0,
            node_id: kiseki_common::ids::NodeId(0),
        },
        wall: kiseki_common::time::WallTime {
            millis_since_epoch: ms,
            timezone: "UTC".into(),
        },
        quality: kiseki_common::time::ClockQuality::Ntp,
    }
}

/// Stamp `event.timestamp` with the current wall clock **only if the
/// emitter left it zero** (ADR-057 §4).
///
/// Emission sites are many and `append` is few, so the timestamp is
/// filled centrally for the same reason `sequence` is: one place that a
/// new emitter cannot forget. A non-zero emitter-supplied timestamp is
/// preserved, so a replayed or forwarded event keeps its original time —
/// which is what makes this safe to call on the replay path too.
///
/// `quality` is deliberately left as the emitter set it. Nothing in this
/// system measures clock quality (every production site hardcodes `Ntp`),
/// so stamping one here would manufacture a fact; see
/// `specs/escalations/2026-12-13-i-t6-clock-quality-is-asserted-never-measured.md`.
pub(crate) fn stamp_if_zero(event: &mut AuditEvent) {
    if event.timestamp.hlc.physical_ms != 0 || event.timestamp.wall.millis_since_epoch != 0 {
        return;
    }
    let ms = now_ms();
    event.timestamp.hlc.physical_ms = ms;
    event.timestamp.wall.millis_since_epoch = ms;
}

/// Audit log operations trait.
///
/// All methods take `&self` — implementations use interior mutability.
pub trait AuditOps {
    /// Append an audit event. Routes to the appropriate tenant or system shard.
    fn append(&self, event: AuditEvent);

    /// Whether every node serves this same log (D29a): a cluster view then
    /// reads one replica rather than fanning out to every node.
    fn is_replicated(&self) -> bool {
        false
    }

    /// The nodes that vote on what is recorded. None if there is no group.
    fn voters(&self) -> Vec<u64> {
        Vec::new()
    }

    /// Query audit events for a tenant or system shard.
    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent>;

    /// Like [`Self::query`], and before what time events may have left that stream: whoever finds
    /// none must not think that nothing happened (`I-A8`). 0 if none ever leaves.
    fn query_told(&self, q: &AuditQuery) -> (Vec<AuditEvent>, u64) {
        (self.query(q), 0)
    }

    /// Get the tip (latest sequence) for a tenant or system shard.
    fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber;

    /// Total event count across all shards.
    fn total_events(&self) -> usize;

    /// Tenant-scoped export (I-A2).
    fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent>;

    /// Append `event` and resolve once it is durable in 𝒜, or fail.
    ///
    /// The path for immediate-class records (`theorem.md` §4 (A) route
    /// (a)). The caller appends *before* the effect and aborts the
    /// operation on `Err`, then appends an outcome record after it
    /// (D29d(d), 2026-12-19): a record written after the effect is lost
    /// by a crash between the two.
    ///
    /// The default is for stores whose `append` cannot fail (the
    /// in-memory and single-node logs): it appends and succeeds. A
    /// replicated store overrides it to await its quorum commit.
    fn append_committed<'a>(
        &'a self,
        event: AuditEvent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), crate::error::AuditError>> + Send + 'a>,
    > {
        self.append(event);
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Shard key: either a tenant or the system shard.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum ShardKey {
    Tenant(OrgId),
    System,
}

/// Per-tenant audit shard.
struct AuditShard {
    events: Vec<AuditEvent>,
    tip: SequenceNumber,
}

/// In-memory audit log with per-tenant sharding.
pub struct AuditLog {
    shards: Mutex<HashMap<ShardKey, AuditShard>>,
}

impl AuditLog {
    /// Create an empty audit log.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shards: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::new()
    }
}

impl AuditOps for AuditLog {
    fn append(&self, mut event: AuditEvent) {
        stamp_if_zero(&mut event);
        // Only the audit Raft group's apply may name an origin (D39e); a
        // caller's value is not authenticated (S3c review F2).
        event.origin_node = None;
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let key = event.tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        let shard = shards.entry(key).or_insert_with(|| AuditShard {
            events: Vec::new(),
            tip: SequenceNumber(0),
        });

        let next_seq = SequenceNumber(crate::audit_policy_kernel::next_audit_sequence(shard.tip.0));
        event.sequence = next_seq;
        shard.tip = next_seq;
        shard.events.push(event);
    }

    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        let shards = self.shards.lock().lock_or_die("store.shards");
        let key = q.tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        let Some(shard) = shards.get(&key) else {
            return Vec::new();
        };

        shard
            .events
            .iter()
            .filter(|e| in_query_scope(e.tenant_id, q.tenant_id))
            .filter(|e| e.sequence >= q.from)
            .filter(|e| q.event_type.as_ref().is_none_or(|t| &e.event_type == t))
            .take(q.limit)
            .cloned()
            .collect()
    }

    fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        let shards = self.shards.lock().lock_or_die("store.shards");
        let key = tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        shards.get(&key).map_or(SequenceNumber(0), |s| s.tip)
    }

    fn total_events(&self) -> usize {
        let shards = self.shards.lock().lock_or_die("store.shards");
        shards.values().map(|s| s.events.len()).sum()
    }

    fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        let shards = self.shards.lock().lock_or_die("store.shards");
        let mut events = Vec::new();

        if let Some(shard) = shards.get(&ShardKey::Tenant(tenant_id)) {
            events.extend(shard.events.iter().cloned());
        }

        events.sort_by_key(|e| e.sequence);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S3c review F2: only the audit Raft group's apply may set
    /// `origin_node`. A non-Raft store drops a caller's value, so it can
    /// reach neither the cluster-admin view as an authenticated name nor a
    /// tenant export (D39d).
    #[test]
    fn a_non_raft_store_drops_a_callers_origin_node() {
        let tenant = OrgId(uuid::Uuid::from_bytes([3u8; 16]));
        let event = AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: stamped_now(),
            event_type: AuditEventType::AdminAction,
            tenant_id: Some(tenant),
            actor: "a".into(),
            description: "d".into(),
            origin_node: Some("forged.example".into()),
        };
        let stores: Vec<(&str, Box<dyn AuditOps>)> = vec![
            ("AuditLog", Box::new(AuditLog::new())),
            (
                "RaftAuditStore",
                Box::new(crate::raft_store::RaftAuditStore::new()),
            ),
        ];
        for (name, store) in stores {
            store.append(event.clone());
            let q = AuditQuery {
                tenant_id: Some(tenant),
                from: SequenceNumber(0),
                limit: 10,
                event_type: None,
            };
            let seen = store.query(&q);
            assert_eq!(seen.len(), 1, "{name}");
            assert_eq!(seen[0].origin_node, None, "{name}: query kept it");
            assert_eq!(
                store.tenant_export(tenant)[0].origin_node,
                None,
                "{name}: export kept it"
            );
        }
    }

    /// I-A2 / I-A3: the query scope is the kernels' decision — a tenant
    /// query admits only that tenant's events, never another tenant's or a
    /// system event; the cluster-admin query admits only system events.
    #[test]
    fn query_scope_is_the_kernel_decision() {
        let a = OrgId(uuid::Uuid::from_u128(1));
        let b = OrgId(uuid::Uuid::from_u128(2));
        assert!(in_query_scope(Some(a), Some(a)));
        assert!(!in_query_scope(Some(b), Some(a)));
        assert!(!in_query_scope(None, Some(a)));
        assert!(in_query_scope(None, None));
        assert!(!in_query_scope(Some(a), None));
    }
    use kiseki_common::ids::NodeId;
    use kiseki_common::time::*;

    fn test_timestamp() -> DeltaTimestamp {
        DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        }
    }

    fn make_event(tenant: Option<OrgId>, event_type: AuditEventType) -> AuditEvent {
        AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: test_timestamp(),
            event_type,
            tenant_id: tenant,
            actor: "test".into(),
            description: "test event".into(),
            origin_node: None,
        }
    }

    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(100))
    }

    /// An event as the keymanager builds one: epoch-zero, because the emitter
    /// reads no clock.
    fn unstamped_event() -> AuditEvent {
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
            event_type: AuditEventType::KeyRotation,
            tenant_id: None,
            actor: "kiseki-keymanager".into(),
            description: "system master key rotated".into(),
            origin_node: None,
        }
    }

    // --- ADR-057 §4: append fills a zero timestamp, preserves a real one ---

    #[test]
    fn append_fills_an_epoch_zero_timestamp() {
        let log = AuditLog::new();
        log.append(unstamped_event());

        let events = log.query(&AuditQuery {
            tenant_id: None,
            from: SequenceNumber(1),
            limit: 10,
            event_type: None,
        });
        assert_eq!(events.len(), 1, "the event should be queryable");

        // Falsifiable both ways: a non-zero value proves `append` stamped
        // it, and a plausible one proves it stamped a clock reading rather
        // than a constant. 1_600_000_000_000 ms is 2020-09-13.
        let ts = &events[0].timestamp;
        assert!(
            ts.hlc.physical_ms > 1_600_000_000_000,
            "append left the HLC at epoch zero: {}",
            ts.hlc.physical_ms
        );
        assert!(
            ts.wall.millis_since_epoch > 1_600_000_000_000,
            "append left the wall clock at epoch zero: {}",
            ts.wall.millis_since_epoch
        );
    }

    #[test]
    fn append_preserves_an_emitter_supplied_timestamp() {
        // A replayed or forwarded event must keep its original time —
        // `append` fills only a zero.
        let log = AuditLog::new();
        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));

        let events = log.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 10,
            event_type: None,
        });
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].timestamp.hlc.physical_ms, 1000,
            "append overwrote a timestamp the emitter had already set"
        );
        assert_eq!(events[0].timestamp.wall.millis_since_epoch, 1000);
        assert_eq!(
            events[0].timestamp.hlc.node_id,
            NodeId(1),
            "stamping must not disturb the rest of the timestamp"
        );
    }

    #[test]
    fn append_and_query() {
        let log = AuditLog::new();
        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        log.append(make_event(Some(test_tenant()), AuditEventType::DataRead));

        let events = log.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 100,
            event_type: None,
        });
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].sequence, SequenceNumber(1));
        assert_eq!(events[1].sequence, SequenceNumber(2));
    }

    #[test]
    fn per_tenant_sharding() {
        let log = AuditLog::new();
        let tenant_a = OrgId(uuid::Uuid::from_u128(1));
        let tenant_b = OrgId(uuid::Uuid::from_u128(2));

        log.append(make_event(Some(tenant_a), AuditEventType::DataWrite));
        log.append(make_event(Some(tenant_b), AuditEventType::DataRead));
        log.append(make_event(None, AuditEventType::AdminAction));

        assert_eq!(log.tip(Some(tenant_a)), SequenceNumber(1));
        assert_eq!(log.tip(Some(tenant_b)), SequenceNumber(1));
        assert_eq!(log.tip(None), SequenceNumber(1));
        assert_eq!(log.total_events(), 3);
    }

    #[test]
    fn query_with_type_filter() {
        let log = AuditLog::new();
        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        log.append(make_event(Some(test_tenant()), AuditEventType::KeyRotation));
        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));

        let writes = log.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 100,
            event_type: Some(AuditEventType::DataWrite),
        });
        assert_eq!(writes.len(), 2);
    }

    #[test]
    fn tenant_export() {
        let log = AuditLog::new();
        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        log.append(make_event(Some(test_tenant()), AuditEventType::KeyRotation));

        let export = log.tenant_export(test_tenant());
        assert_eq!(export.len(), 2);
    }

    #[test]
    fn empty_query() {
        let log = AuditLog::new();
        let events = log.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 100,
            event_type: None,
        });
        assert_eq!(events, [] as [crate::event::AuditEvent; 0]);
    }

    #[test]
    fn append_only_order_preserved_ia1() {
        let log = AuditLog::new();

        // Append 5 events and verify they come back in order with
        // monotonically increasing sequence numbers.
        for _ in 0..5 {
            log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        }

        let events = log.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 100,
            event_type: None,
        });
        assert_eq!(events.len(), 5);

        // Verify monotonic ordering.
        for i in 0..events.len() - 1 {
            assert!(
                events[i].sequence < events[i + 1].sequence,
                "sequence numbers must be strictly increasing"
            );
        }

        // I-A1: no mutation API — AuditOps has append/query/tip/export but
        // no update or delete methods. The trait itself enforces append-only.
    }

    #[test]
    fn event_count_matches_after_multiple_appends() {
        let log = AuditLog::new();
        assert_eq!(log.total_events(), 0);

        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        log.append(make_event(Some(test_tenant()), AuditEventType::DataRead));
        log.append(make_event(None, AuditEventType::AdminAction));

        assert_eq!(log.total_events(), 3);
    }

    #[test]
    fn empty_store_returns_empty_results() {
        let log = AuditLog::new();

        // Query returns empty.
        let events = log.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 100,
            event_type: None,
        });
        assert_eq!(events, [] as [crate::event::AuditEvent; 0]);

        // Tip is zero.
        assert_eq!(log.tip(Some(test_tenant())), SequenceNumber(0));
        assert_eq!(log.tip(None), SequenceNumber(0));

        // Total is zero.
        assert_eq!(log.total_events(), 0);

        // Export returns empty.
        let export = log.tenant_export(test_tenant());
        assert_eq!(export, [] as [crate::event::AuditEvent; 0]);
    }

    #[test]
    fn tip_advances_with_appends() {
        let log = AuditLog::new();
        assert_eq!(log.tip(Some(test_tenant())), SequenceNumber(0));

        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        assert_eq!(log.tip(Some(test_tenant())), SequenceNumber(1));

        log.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        assert_eq!(log.tip(Some(test_tenant())), SequenceNumber(2));
    }
}
