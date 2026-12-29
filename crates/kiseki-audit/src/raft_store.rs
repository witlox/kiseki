//! Raft-ready audit store — append-only command log state machine.
//!
//! Per-tenant audit shards as separate command logs. The state machine
//! is strictly append-only — no command can mutate or delete an
//! existing event (I-A1).

use std::collections::HashMap;
use std::sync::Mutex;

use kiseki_common::ids::{OrgId, SequenceNumber};
use kiseki_common::time::DeltaTimestamp;
use serde::{Deserialize, Serialize};

use crate::event::{AuditEvent, AuditEventType};
use crate::store::{AuditOps, AuditQuery};
use crate::text::AuditText;
use kiseki_common::locks::LockOrDie;

/// Audit commands — append-only by construction.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AuditCommand {
    /// Append an event to a tenant or system shard.
    ///
    /// **Legacy, read-only (ADR-057 §4).** Carries no timestamp, so a
    /// replay of one of these cannot recover when the event happened and
    /// falls back to deriving a time from the log index. Retained because
    /// existing persisted logs contain it; nothing writes it any more.
    AppendEvent {
        /// Tenant ID (None = system shard).
        tenant_id: Option<[u8; 16]>,
        /// Event type name.
        event_type: String,
        /// Actor.
        actor: String,
        /// Description.
        description: String,
    },
    /// Append an event, carrying the time it happened (ADR-057 §4).
    ///
    /// Appended **after** `AppendEvent` deliberately: `postcard` encodes
    /// the enum discriminant as a varint index, so adding a variant at
    /// the end leaves every previously written record decoding exactly as
    /// before. Adding a field to `AppendEvent` instead would not have
    /// been compatible — postcard is positional and non-self-describing,
    /// so an old record would hit end-of-input reading the new field, and
    /// `FjallLogStore`'s `RECORD_SCHEMA_VERSION`
    /// (`fjall_log_store.rs:58`) cannot help: it is one constant shared
    /// by every store built on it, and `decode` only rejects
    /// `version > supported` rather than dispatching per version.
    AppendEventAt {
        /// Tenant ID (None = system shard).
        tenant_id: Option<[u8; 16]>,
        /// Event type name.
        event_type: String,
        /// Actor.
        actor: String,
        /// Description.
        description: String,
        /// When the event happened, as stamped at the emission site or
        /// filled centrally by `append`.
        timestamp: DeltaTimestamp,
    },
    /// Append an event, carrying its origin as an idempotency key
    /// (D29a, adversary review of D29a-iii, 2026-12-19). A record
    /// forwarded from a follower may be proposed twice, for example after
    /// a timeout whose first attempt did commit; the state machine applies
    /// one `(origin_node, origin_incarnation, origin_seq)` once. After
    /// `AppendEventAt` for the same postcard reason.
    AppendEventFrom {
        /// The node that first emitted the record: its authenticated FQDN
        /// (D39e, 2026-12-20; was the Raft id). The leader sets it from the
        /// caller's certificate, never from the request. Changed while no
        /// audit Raft group ran in production, so no persisted log holds the
        /// old `u64` form.
        origin_node: String,
        /// The origin boot's incarnation (`OriginSequence`), fresh at every
        /// server start, so no later boot shares an earlier one's window
        /// (S3c review F3). Self-declared by a bound voter; it scopes that
        /// voter's own windows and names no identity.
        origin_incarnation: u64,
        /// That node's sequence number for the record, unique per origin.
        origin_seq: u64,
        /// Tenant ID (None = system shard).
        tenant_id: Option<[u8; 16]>,
        /// Event type name.
        event_type: String,
        /// Actor.
        actor: String,
        /// Description.
        description: String,
        /// When the event happened.
        timestamp: DeltaTimestamp,
    },
    /// About the records of operations (`I-NG7`), which are not events of this log.
    Operations(crate::operations::ledger::Change),
    /// About how long events are kept (`I-A8`).
    Age(crate::raft::Age),
}

impl std::fmt::Display for AuditCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AppendEvent { event_type, .. } => write!(f, "AppendEvent({event_type})"),
            Self::AppendEventAt { event_type, .. } => write!(f, "AppendEventAt({event_type})"),
            Self::AppendEventFrom {
                event_type,
                origin_node,
                origin_incarnation,
                origin_seq,
                ..
            } => write!(
                f,
                "AppendEventFrom({event_type}, {origin_node}/{origin_incarnation}/{origin_seq})"
            ),
            Self::Operations(change) => write!(f, "Operations({change})"),
            Self::Age(age) => write!(f, "Age({age:?})"),
        }
    }
}

/// Shard key.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum ShardKey {
    Tenant(OrgId),
    System,
}

/// Per-shard state.
struct AuditShard {
    events: Vec<AuditEvent>,
    tip: SequenceNumber,
}

/// Inner state.
struct Inner {
    shards: HashMap<ShardKey, AuditShard>,
    log: Vec<(u64, AuditCommand)>,
    last_applied: u64,
}

/// Raft-ready audit log with command log.
pub struct RaftAuditStore {
    inner: Mutex<Inner>,
}

impl RaftAuditStore {
    /// Create an empty audit store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                shards: HashMap::new(),
                log: Vec::new(),
                last_applied: 0,
            }),
        }
    }

    /// Get the command log length.
    #[must_use]
    pub fn log_length(&self) -> usize {
        self.inner.lock().lock_or_die("raft_store.inner").log.len()
    }

    /// Get a snapshot of the current command log.
    #[must_use]
    pub fn command_log(&self) -> Vec<(u64, AuditCommand)> {
        self.inner
            .lock()
            .lock_or_die("raft_store.inner")
            .log
            .clone()
    }

    /// Apply a command externally (for persistent store wrapper).
    /// Returns the log index assigned to this command.
    pub fn apply_command_external(&self, event: AuditEvent) -> u64 {
        // Delegates to the AuditOps::append impl, then returns index.
        self.append(event);
        self.log_length() as u64
    }

    /// Reconstruct a `RaftAuditStore` from a persisted command log.
    pub fn from_commands(commands: impl Iterator<Item = (u64, AuditCommand)>) -> Self {
        let store = Self::new();
        {
            let mut inner = store.inner.lock().lock_or_die("raft_store.inner");
            for (idx, cmd) in commands {
                inner.log.push((idx, cmd));
            }
        }
        store.replay();
        store
    }

    /// Replay the command log to rebuild state (e.g., after snapshot restore).
    pub fn replay(&self) {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");

        let log = inner.log.clone();
        inner.shards.clear();
        inner.last_applied = 0;

        for (index, cmd) in &log {
            if *index <= inner.last_applied {
                continue;
            }
            inner.last_applied = *index;

            // `AppendEventAt` carries the real time; the legacy
            // `AppendEvent` does not, so for those we keep deriving a
            // monotonic stand-in from the log index exactly as before —
            // a replay of an old log reproduces its previous timestamps
            // rather than inventing new wall-clock ones.
            let (tenant_id, event_type, actor, description, persisted_ts) = match cmd {
                AuditCommand::AppendEvent {
                    tenant_id,
                    event_type,
                    actor,
                    description,
                } => (tenant_id, event_type, actor, description, None),
                // The single-node command-log store has no forwarding, so
                // it never sees a duplicate origin; the key is ignored.
                AuditCommand::AppendEventAt {
                    tenant_id,
                    event_type,
                    actor,
                    description,
                    timestamp,
                }
                | AuditCommand::AppendEventFrom {
                    tenant_id,
                    event_type,
                    actor,
                    description,
                    timestamp,
                    ..
                } => (
                    tenant_id,
                    event_type,
                    actor,
                    description,
                    Some(timestamp.clone()),
                ),
                // Not an event. This store has none of them.
                AuditCommand::Operations(_) | AuditCommand::Age(_) => continue,
            };
            {
                let org_id = tenant_id.map(|b| OrgId(uuid::Uuid::from_bytes(b)));
                let key = org_id.map_or(ShardKey::System, ShardKey::Tenant);
                let shard = inner.shards.entry(key).or_insert_with(|| AuditShard {
                    events: Vec::new(),
                    tip: SequenceNumber(0),
                });

                let next_seq =
                    SequenceNumber(crate::audit_policy_kernel::next_audit_sequence(shard.tip.0));
                let timestamp = persisted_ts.unwrap_or_else(|| DeltaTimestamp {
                    hlc: kiseki_common::time::HybridLogicalClock {
                        physical_ms: *index,
                        logical: 0,
                        node_id: kiseki_common::ids::NodeId(0),
                    },
                    wall: kiseki_common::time::WallTime {
                        millis_since_epoch: *index,
                        timezone: "UTC".into(),
                    },
                    quality: kiseki_common::time::ClockQuality::Ntp,
                });

                shard.events.push(AuditEvent {
                    sequence: next_seq,
                    timestamp,
                    event_type: Self::event_type_from_str(event_type),
                    tenant_id: org_id,
                    actor: AuditText::of_record(actor.clone()),
                    description: AuditText::of_record(description.clone()),
                    origin_node: None,
                });
                shard.tip = next_seq;
            }
        }
    }

    pub(crate) fn event_type_from_str(s: &str) -> AuditEventType {
        match s {
            "KeyGeneration" => AuditEventType::KeyGeneration,
            "KeyRotation" => AuditEventType::KeyRotation,
            "KeyDestruction" => AuditEventType::KeyDestruction,
            "KeyAccess" => AuditEventType::KeyAccess,
            "ReEncryption" => AuditEventType::ReEncryption,
            "DataRead" => AuditEventType::DataRead,
            "DataWrite" => AuditEventType::DataWrite,
            "DataDelete" => AuditEventType::DataDelete,
            "AuthSuccess" => AuditEventType::AuthSuccess,
            "AuthFailure" => AuditEventType::AuthFailure,
            "TenantLifecycle" => AuditEventType::TenantLifecycle,
            "PolicyChange" => AuditEventType::PolicyChange,
            "MaintenanceMode" => AuditEventType::MaintenanceMode,
            "AdvisoryWorkflow" => AuditEventType::AdvisoryWorkflow,
            "AdvisoryHint" => AuditEventType::AdvisoryHint,
            "AdvisoryBudgetExceeded" => AuditEventType::AdvisoryBudgetExceeded,
            "SecurityDowngradeEnabled" => AuditEventType::SecurityDowngradeEnabled,
            "NativeLease" => AuditEventType::NativeLease,
            _ => AuditEventType::AdminAction,
        }
    }

    /// Convert an `AuditEventType` to its string representation.
    #[must_use]
    pub fn event_type_to_str_pub(t: &AuditEventType) -> &'static str {
        Self::event_type_to_str(t)
    }

    fn event_type_to_str(t: &AuditEventType) -> &'static str {
        match t {
            AuditEventType::KeyGeneration => "KeyGeneration",
            AuditEventType::KeyRotation => "KeyRotation",
            AuditEventType::KeyDestruction => "KeyDestruction",
            AuditEventType::KeyAccess => "KeyAccess",
            AuditEventType::ReEncryption => "ReEncryption",
            AuditEventType::DataRead => "DataRead",
            AuditEventType::DataWrite => "DataWrite",
            AuditEventType::DataDelete => "DataDelete",
            AuditEventType::AuthSuccess => "AuthSuccess",
            AuditEventType::AuthFailure => "AuthFailure",
            AuditEventType::TenantLifecycle => "TenantLifecycle",
            AuditEventType::AdminAction => "AdminAction",
            AuditEventType::PolicyChange => "PolicyChange",
            AuditEventType::MaintenanceMode => "MaintenanceMode",
            AuditEventType::AdvisoryWorkflow => "AdvisoryWorkflow",
            AuditEventType::AdvisoryHint => "AdvisoryHint",
            AuditEventType::AdvisoryBudgetExceeded => "AdvisoryBudgetExceeded",
            AuditEventType::SecurityDowngradeEnabled => "SecurityDowngradeEnabled",
            AuditEventType::NativeLease => "NativeLease",
        }
    }
}

impl Default for RaftAuditStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AuditOps for RaftAuditStore {
    fn append(&self, event: AuditEvent) {
        let mut event = event;
        crate::store::stamp_if_zero(&mut event);
        // Only the audit Raft group's apply may name an origin (D39e); a
        // caller's value is not authenticated, and `AppendEventAt` would
        // not persist it anyway (S3c review F2).
        event.origin_node = None;
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");

        let cmd = AuditCommand::AppendEventAt {
            tenant_id: event.tenant_id.map(|o| *o.0.as_bytes()),
            event_type: Self::event_type_to_str(&event.event_type).to_owned(),
            actor: event.actor.as_str().to_owned(),
            description: event.description.as_str().to_owned(),
            timestamp: event.timestamp.clone(),
        };

        let index = inner.log.len() as u64 + 1;
        inner.log.push((index, cmd));
        inner.last_applied = index;

        // Apply to state.
        let key = event.tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        let shard = inner.shards.entry(key).or_insert_with(|| AuditShard {
            events: Vec::new(),
            tip: SequenceNumber(0),
        });

        let next_seq = SequenceNumber(crate::audit_policy_kernel::next_audit_sequence(shard.tip.0));
        let mut stored_event = event;
        stored_event.sequence = next_seq;
        shard.tip = next_seq;
        shard.events.push(stored_event);
    }

    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        let key = q.tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        let Some(shard) = inner.shards.get(&key) else {
            return Vec::new();
        };

        shard
            .events
            .iter()
            .filter(|e| crate::store::in_query_scope(e.tenant_id, q.tenant_id))
            .filter(|e| e.sequence >= q.from)
            .filter(|e| q.event_type.as_ref().is_none_or(|t| &e.event_type == t))
            .take(q.limit)
            .cloned()
            .collect()
    }

    fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        let key = tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        inner.shards.get(&key).map_or(SequenceNumber(0), |s| s.tip)
    }

    fn total_events(&self) -> usize {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        inner.shards.values().map(|s| s.events.len()).sum()
    }

    fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        let mut events = Vec::new();
        if let Some(shard) = inner.shards.get(&ShardKey::Tenant(tenant_id)) {
            events.extend(shard.events.iter().cloned());
        }
        events.sort_by_key(|e| e.sequence);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    // --- ADR-057 §4: the timestamp survives a replay ---

    #[test]
    fn replay_restores_the_persisted_timestamp() {
        let store = RaftAuditStore::new();
        store.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        store.replay();

        let events = store.tenant_export(test_tenant());
        assert_eq!(events.len(), 1);
        // Before `AppendEventAt`, replay derived the time from the log
        // index, so this read 1 instead of 1000 — the event survived but
        // the time it happened did not.
        assert_eq!(
            events[0].timestamp.hlc.physical_ms, 1000,
            "replay lost the event's timestamp and substituted the log index"
        );
        assert_eq!(events[0].timestamp.wall.millis_since_epoch, 1000);
    }

    #[test]
    fn replay_of_a_legacy_append_event_keeps_index_derived_time() {
        // An existing persisted log contains `AppendEvent`, which carries
        // no timestamp. Replaying it must behave exactly as it did before
        // this change rather than failing or stamping a fresh clock
        // reading onto a historical event.
        let store = RaftAuditStore::new();
        {
            let mut inner = store.inner.lock().lock_or_die("test");
            inner.log.push((
                7,
                AuditCommand::AppendEvent {
                    tenant_id: Some(*test_tenant().0.as_bytes()),
                    event_type: "DataWrite".to_owned(),
                    actor: "legacy".to_owned(),
                    description: "written before ADR-057".to_owned(),
                },
            ));
        }
        store.replay();

        let events = store.tenant_export(test_tenant());
        assert_eq!(events.len(), 1, "a legacy command must still replay");
        assert_eq!(
            events[0].timestamp.hlc.physical_ms, 7,
            "legacy replay should still derive the time from the log index"
        );
        assert_eq!(events[0].actor, "legacy");
    }

    #[test]
    fn legacy_append_event_still_decodes_after_the_variant_was_added() {
        // The compatibility claim in `AppendEventAt`'s doc comment: adding
        // a variant at the END of the enum leaves previously written
        // postcard records decoding unchanged, because the discriminant is
        // a varint index. If anyone inserts a variant above `AppendEvent`,
        // this fails — which is the whole point of the test.
        let legacy = AuditCommand::AppendEvent {
            tenant_id: Some(*test_tenant().0.as_bytes()),
            event_type: "DataWrite".to_owned(),
            actor: "legacy".to_owned(),
            description: "written before ADR-057".to_owned(),
        };
        let bytes = postcard::to_stdvec(&legacy).expect("encode");
        assert_eq!(bytes[0], 0, "AppendEvent must stay discriminant 0");

        let decoded: AuditCommand = postcard::from_bytes(&bytes).expect("decode");
        match decoded {
            AuditCommand::AppendEvent { actor, .. } => assert_eq!(actor, "legacy"),
            _ => {
                panic!("a legacy record decoded as the new variant — discriminants shifted")
            }
        }

        // And the new variant must encode as 1, after it.
        let fresh = AuditCommand::AppendEventAt {
            tenant_id: None,
            event_type: "KeyRotation".to_owned(),
            actor: "kiseki-keymanager".to_owned(),
            description: "rotated".to_owned(),
            timestamp: test_timestamp(),
        };
        let fresh_bytes = postcard::to_stdvec(&fresh).expect("encode");
        assert_eq!(fresh_bytes[0], 1, "AppendEventAt must be discriminant 1");
    }

    #[test]
    fn append_via_command_log() {
        let store = RaftAuditStore::new();
        store.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));

        assert_eq!(store.log_length(), 1);
        assert_eq!(store.tip(Some(test_tenant())), SequenceNumber(1));
    }

    #[test]
    fn per_tenant_isolation() {
        let store = RaftAuditStore::new();
        let t1 = OrgId(uuid::Uuid::from_u128(1));
        let t2 = OrgId(uuid::Uuid::from_u128(2));

        store.append(make_event(Some(t1), AuditEventType::DataWrite));
        store.append(make_event(Some(t2), AuditEventType::DataRead));
        store.append(make_event(None, AuditEventType::AdminAction));

        assert_eq!(store.tip(Some(t1)), SequenceNumber(1));
        assert_eq!(store.tip(Some(t2)), SequenceNumber(1));
        assert_eq!(store.tip(None), SequenceNumber(1));
        assert_eq!(store.total_events(), 3);
    }

    #[test]
    fn append_only_no_mutation() {
        let store = RaftAuditStore::new();
        store.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        store.append(make_event(Some(test_tenant()), AuditEventType::DataRead));

        // Both events exist — no mutation possible.
        let events = store.query(&AuditQuery {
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
    fn replay_rebuilds_state() {
        let store = RaftAuditStore::new();
        store.append(make_event(Some(test_tenant()), AuditEventType::DataWrite));
        store.append(make_event(Some(test_tenant()), AuditEventType::KeyRotation));
        store.append(make_event(None, AuditEventType::AdminAction));

        // Replay from log.
        store.replay();

        // State should be identical after replay.
        assert_eq!(store.tip(Some(test_tenant())), SequenceNumber(2));
        assert_eq!(store.tip(None), SequenceNumber(1));
        assert_eq!(store.total_events(), 3);

        let events = store.query(&AuditQuery {
            tenant_id: Some(test_tenant()),
            from: SequenceNumber(1),
            limit: 100,
            event_type: None,
        });
        assert_eq!(events.len(), 2);
    }
}
