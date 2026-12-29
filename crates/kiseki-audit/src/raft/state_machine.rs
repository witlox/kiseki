//! openraft state machine for Audit shards — append-only (I-A1).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::io::Cursor;
use std::sync::Arc;

use futures::TryStreamExt;
use kiseki_common::ids::{OrgId, SequenceNumber};
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftStateMachine, Snapshot};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder, StoredMembership};
use serde::{Deserialize, Serialize};

use std::collections::BTreeSet;

use super::ages::{Ages, StreamMark};
use super::types::{AuditResponse, AuditTypeConfig};
use crate::event::{AuditEvent, AuditEventType};
use crate::operations::ledger::{Change, Ledger};
use crate::raft_store::AuditCommand;
use crate::store::AuditQuery;
use crate::text::AuditText;

type C = AuditTypeConfig;

/// Shard key for per-tenant event storage.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub(crate) enum ShardKey {
    Tenant([u8; 16]),
    System,
}

/// Per-shard state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SmShard {
    pub(super) events: Vec<AuditEvent>,
    pub(super) tip: SequenceNumber,
    /// The first ones are over first. Their times go up, as the numbers do.
    #[serde(default)]
    pub(super) marks: VecDeque<StreamMark>,
    /// What was taken before this has left (`I-A8`). It only advances.
    #[serde(default)]
    pub(super) horizon_ms: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct AuditSnapshot {
    event_count: u64,
    /// As `(key, shard)` pairs: `serde_json` refuses `ShardKey::Tenant`, a
    /// newtype variant, as a map key, so any snapshot holding a tenant
    /// shard failed to build (#373 item 5).
    #[serde(with = "shard_pairs")]
    shards: HashMap<ShardKey, SmShard>,
    /// The idempotency windows per origin node (`AppendEventFrom`).
    /// Defaulted so snapshots written before `origins` existed still parse.
    /// A snapshot holding the pre-incarnation shape (one set per FQDN) is
    /// refused as `InvalidData`, not misread; none exists, since no audit Raft
    /// group has run in production.
    #[serde(default)]
    origins: HashMap<String, OriginWindows>,
    /// A snapshot from before there were any does not have it.
    #[serde(default)]
    operations: Ledger,
    #[serde(default)]
    ages: Ages,
}

/// How many recent `origin_seq`s the state machine remembers per origin
/// node (D31c, 2026-12-19). A retry of a record older than this many later
/// records from the same node would be applied twice. The forwarder never
/// issues a key this many past its oldest unresolved one (2d-3a review
/// F1), which holds with no retry deadline. The assertion below is the
/// earlier sizing, one origin's output over a 15 s horizon under D32b
/// (1000/s plus a 2000 burst = 17 000), kept as a floor.
pub const ORIGIN_WINDOW: usize = 32_768;

const _: () = assert!(ORIGIN_WINDOW >= 1000 * 15 + 2000);

/// How many incarnations' windows the state machine keeps per origin FQDN
/// (S3c review F3, architect default 2026-12-21). Every server start is a new
/// incarnation; the oldest first-seen window is evicted beyond this, so a
/// voter cannot grow the leader's memory by rotating incarnations. An
/// evicted incarnation belongs to a boot that has since been replaced
/// several times, and forwarding retries only in-process (with no deadline
/// for background records, but never past the process), so its retries
/// have stopped. If one still arrived it would apply again: a duplicate,
/// never a loss.
pub const MAX_INCARNATIONS: usize = 4;

/// One origin FQDN's windows, as `(incarnation, seen origin_seqs)`, oldest
/// first-seen first.
pub(crate) type OriginWindows = Vec<(u64, BTreeSet<u64>)>;

mod shard_pairs {
    use super::{HashMap, ShardKey, SmShard};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        m: &HashMap<ShardKey, SmShard>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        m.iter().collect::<Vec<_>>().serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<HashMap<ShardKey, SmShard>, D::Error> {
        Ok(Vec::<(ShardKey, SmShard)>::deserialize(d)?
            .into_iter()
            .collect())
    }
}

pub struct AuditSmInner {
    pub(crate) event_count: u64,
    pub(crate) shards: HashMap<ShardKey, SmShard>,
    /// Recently applied `origin_seq`s per origin node (`ORIGIN_WINDOW`).
    pub(crate) origins: HashMap<String, OriginWindows>,
    /// What nodes handed over of the records of operations.
    pub(crate) operations: Ledger,
    pub(super) ages: Ages,
    last_applied_log: Option<LogIdOf<C>>,
    last_membership: StoredMembershipOf<C>,
}

impl AuditSmInner {
    pub(crate) fn new() -> Self {
        Self {
            event_count: 0,
            shards: HashMap::new(),
            origins: HashMap::new(),
            operations: Ledger::default(),
            ages: Ages::default(),
            last_applied_log: None,
            last_membership: StoredMembershipOf::<C>::default(),
        }
    }

    /// Query events from the state machine.
    pub(crate) fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        let key = q
            .tenant_id
            .map_or(ShardKey::System, |o| ShardKey::Tenant(*o.0.as_bytes()));
        let Some(shard) = self.shards.get(&key) else {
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

    /// Get tip for a tenant or system shard.
    pub(crate) fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        let key = tenant_id.map_or(ShardKey::System, |o| ShardKey::Tenant(*o.0.as_bytes()));
        self.shards.get(&key).map_or(SequenceNumber(0), |s| s.tip)
    }

    /// Total event count across all shards.
    pub(crate) fn total_events(&self) -> usize {
        self.shards.values().map(|s| s.events.len()).sum()
    }

    /// Export all events for a specific tenant.
    pub(crate) fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        let key = ShardKey::Tenant(*tenant_id.0.as_bytes());
        let Some(shard) = self.shards.get(&key) else {
            return Vec::new();
        };
        let mut events = shard.events.clone();
        events.sort_by_key(|e| e.sequence);
        // D39d: which node forwarded a record is cluster topology, not the
        // tenant's to see.
        for e in &mut events {
            e.origin_node = None;
        }
        events
    }

    /// Apply a command to the state machine, constructing and storing the event.
    ///
    /// Returns `false` for an `AppendEventFrom` whose origin key was
    /// already applied: the record is not appended a second time.
    pub(super) fn apply_command(&mut self, cmd: &AuditCommand) -> bool {
        if let AuditCommand::AppendEventFrom {
            origin_node,
            origin_incarnation,
            origin_seq,
            ..
        } = cmd
        {
            let windows = self.origins.entry(origin_node.clone()).or_default();
            let at = if let Some(i) = windows
                .iter()
                .position(|(inc, _)| inc == origin_incarnation)
            {
                i
            } else {
                windows.push((*origin_incarnation, BTreeSet::new()));
                if windows.len() > MAX_INCARNATIONS {
                    windows.remove(0);
                }
                windows.len() - 1
            };
            let seen = &mut windows[at].1;
            if !seen.insert(*origin_seq) {
                return false;
            }
            while seen.len() > ORIGIN_WINDOW {
                seen.pop_first();
            }
        }
        // ADR-057 §4: `AppendEventAt` carries the time the event
        // happened. The legacy `AppendEvent` does not, so for those the
        // log index stands in as a monotonic ordering key exactly as
        // before — applying an old log reproduces its previous
        // timestamps rather than inventing new wall-clock ones.
        let origin_node = match cmd {
            AuditCommand::AppendEventFrom { origin_node, .. } => Some(origin_node.clone()),
            _ => None,
        };
        let (tenant_id, event_type, actor, description, persisted_ts) = match cmd {
            AuditCommand::AppendEvent {
                tenant_id,
                event_type,
                actor,
                description,
            } => (tenant_id, event_type, actor, description, None),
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
            // Not an event: `apply` gives it to the ledger.
            AuditCommand::Operations(_) | AuditCommand::Age(_) => return false,
        };

        let org_id = tenant_id.map(|b| OrgId(uuid::Uuid::from_bytes(b)));
        let key = tenant_id.map_or(ShardKey::System, ShardKey::Tenant);
        let shard = self.shards.entry(key).or_insert_with(|| SmShard {
            events: Vec::new(),
            tip: SequenceNumber(0),
            marks: VecDeque::new(),
            horizon_ms: 0,
        });

        // I-A1: the verified kernel, as `AuditLog::append` uses. This is the
        // server's path since 2d-3c.
        let next_seq = SequenceNumber(crate::audit_policy_kernel::next_audit_sequence(shard.tip.0));
        let log_index = self
            .last_applied_log
            .as_ref()
            .map_or(0, openraft::LogId::index);
        let timestamp = persisted_ts.unwrap_or_else(|| kiseki_common::time::DeltaTimestamp {
            hlc: kiseki_common::time::HybridLogicalClock {
                physical_ms: log_index,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(0),
            },
            wall: kiseki_common::time::WallTime {
                millis_since_epoch: log_index,
                timezone: "UTC".into(),
            },
            quality: kiseki_common::time::ClockQuality::Ntp,
        });

        shard.events.push(AuditEvent {
            sequence: next_seq,
            timestamp,
            event_type: event_type_from_str(event_type),
            tenant_id: org_id,
            actor: AuditText::of_record(actor.clone()),
            description: AuditText::of_record(description.clone()),
            origin_node,
        });
        shard.tip = next_seq;
        self.event_count += 1;
        true
    }
}

/// The one decoder, shared with `RaftAuditStore`. A second copy here
/// lacked `SecurityDowngradeEnabled`, so a replicated record of that type
/// came back as `AdminAction` (found 2026-12-19).
fn event_type_from_str(s: &str) -> AuditEventType {
    crate::raft_store::RaftAuditStore::event_type_from_str(s)
}

#[derive(Clone)]
pub struct AuditStateMachine {
    inner: Arc<std::sync::Mutex<AuditSmInner>>,
    /// Where the latest snapshot is persisted (D29a-i, as #372 for the log
    /// shards). `None` for an in-memory group.
    snapshot_path: Option<Arc<std::path::PathBuf>>,
}

impl AuditStateMachine {
    pub(crate) fn new(inner: Arc<std::sync::Mutex<AuditSmInner>>) -> Self {
        Self {
            inner,
            snapshot_path: None,
        }
    }

    /// Persist every built or installed snapshot at `path`, and offer it
    /// back after a restart. Without this, openraft's purge behind a
    /// snapshot drops audit events on restart, which breaks I-A1.
    pub(crate) fn with_snapshot_path(mut self, path: std::path::PathBuf) -> Self {
        self.snapshot_path = Some(Arc::new(path));
        self
    }
}

/// Lock the shared state. Raft state is a data-path lock: a panic under
/// it can leave an entry half-applied (`last_applied_log` is set before
/// `apply_command`), so poison is fatal, per `kiseki_common::locks`.
pub(crate) fn lock(m: &std::sync::Mutex<AuditSmInner>) -> std::sync::MutexGuard<'_, AuditSmInner> {
    use kiseki_common::locks::LockOrDie as _;
    m.lock().lock_or_die("audit.state_machine")
}

impl RaftSnapshotBuilder<C> for AuditStateMachine {
    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C>, io::Error> {
        // Copy under the lock, serialize and persist after it: readers
        // (2d's synchronous `AuditOps`) never wait on the disk.
        let (snap, last_applied_log, last_membership) = {
            let inner = lock(&self.inner);
            (
                AuditSnapshot {
                    event_count: inner.event_count,
                    shards: inner.shards.clone(),
                    origins: inner.origins.clone(),
                    operations: inner.operations.clone(),
                    ages: inner.ages.clone(),
                },
                inner.last_applied_log,
                inner.last_membership.clone(),
            )
        };
        let data = serde_json::to_vec(&snap).map_err(io::Error::other)?;
        let snapshot_id = format!(
            "snap-{}",
            last_applied_log.as_ref().map_or(0, openraft::LogId::index)
        );
        let meta = SnapshotMetaOf::<C> {
            last_log_id: last_applied_log,
            last_membership,
            snapshot_id,
        };
        // On disk before openraft may purge the log behind it. A failed
        // write fails the build, so nothing is purged.
        if let Some(ref path) = self.snapshot_path {
            kiseki_raft::snapshot_file::persist_snapshot::<C>(path, &meta, &data)?;
        }
        Ok(Snapshot {
            meta,
            snapshot: Cursor::new(data),
        })
    }
}

impl RaftStateMachine<C> for AuditStateMachine {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<C>>, StoredMembershipOf<C>), io::Error> {
        let inner = lock(&self.inner);
        Ok((inner.last_applied_log, inner.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: futures::Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        // The lock is taken per entry: a std guard cannot be held across the
        // stream's await, and each entry is applied atomically.
        while let Some((entry, responder)) = entries.try_next().await? {
            let mut inner = lock(&self.inner);
            inner.last_applied_log = Some(entry.log_id);
            let response = match &entry.payload {
                EntryPayload::Blank => AuditResponse::Ok,
                EntryPayload::Normal(AuditCommand::Operations(change)) => {
                    AuditResponse::Operations(match change {
                        Change::Received {
                            tenant,
                            generation,
                            of,
                            events,
                            by,
                        } => inner.received(*tenant, *generation, of, *events, by),
                        change => inner.operations.apply(change),
                    })
                }
                EntryPayload::Normal(AuditCommand::Age(age)) => AuditResponse::Age(inner.age(age)),
                EntryPayload::Normal(cmd) => {
                    if inner.apply_command(cmd) {
                        AuditResponse::Appended
                    } else {
                        // An `AppendEventFrom` whose origin key was already
                        // applied: a retry, not a new record.
                        AuditResponse::Duplicate
                    }
                }
                EntryPayload::Membership(mem) => {
                    inner.last_membership = StoredMembership::new(Some(entry.log_id), mem.clone());
                    AuditResponse::Ok
                }
            };
            drop(inner);
            if let Some(responder) = responder {
                responder.send(response);
            }
        }
        Ok(())
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<<C as openraft::RaftTypeConfig>::SnapshotData, io::Error> {
        Ok(Cursor::new(Vec::new()))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<C>,
        snapshot: <C as openraft::RaftTypeConfig>::SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let snap: AuditSnapshot = serde_json::from_slice(&data)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // openraft purges the log up to an installed snapshot, so it must be
        // durable before the install is acknowledged.
        if let Some(ref path) = self.snapshot_path {
            kiseki_raft::snapshot_file::persist_snapshot::<C>(path, meta, &data)?;
        }
        let mut inner = lock(&self.inner);
        inner.event_count = snap.event_count;
        inner.shards = snap.shards;
        inner.origins = snap.origins;
        inner.operations = snap.operations;
        inner.ages = snap.ages;
        inner.last_applied_log = meta.last_log_id;
        inner.last_membership = meta.last_membership.clone();
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C>>, io::Error> {
        let inner = lock(&self.inner);
        let Some(ref last) = inner.last_applied_log else {
            // An empty machine is a restart. openraft asks for the current
            // snapshot to restore from before re-applying the retained log.
            let Some(ref path) = self.snapshot_path else {
                return Ok(None);
            };
            return Ok(kiseki_raft::snapshot_file::load_snapshot::<C>(path)?.map(
                |(meta, data)| Snapshot {
                    meta,
                    snapshot: Cursor::new(data),
                },
            ));
        };
        let snap = AuditSnapshot {
            event_count: inner.event_count,
            shards: inner.shards.clone(),
            origins: inner.origins.clone(),
            operations: inner.operations.clone(),
            ages: inner.ages.clone(),
        };
        let data = serde_json::to_vec(&snap).map_err(io::Error::other)?;
        let meta = SnapshotMetaOf::<C> {
            last_log_id: Some(*last),
            last_membership: inner.last_membership.clone(),
            snapshot_id: format!("snap-{}", last.index()),
        };
        Ok(Some(Snapshot {
            meta,
            snapshot: Cursor::new(data),
        }))
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    /// #373 item 5: a snapshot holding a tenant shard serializes and
    /// round-trips. `ShardKey::Tenant` is a newtype variant, which
    /// `serde_json` refuses as a map key.
    #[test]
    fn a_snapshot_with_a_tenant_shard_round_trips_373() {
        let mut inner = AuditSmInner::new();
        for tenant_id in [Some([1u8; 16]), None] {
            inner.apply_command(&AuditCommand::AppendEvent {
                tenant_id,
                event_type: "t".into(),
                actor: "a".into(),
                description: "d".into(),
            });
        }
        let snap = AuditSnapshot {
            event_count: inner.event_count,
            shards: inner.shards.clone(),
            origins: inner.origins.clone(),
            operations: inner.operations.clone(),
            ages: inner.ages.clone(),
        };
        let bytes = serde_json::to_vec(&snap).expect("snapshot serializes");
        let back: AuditSnapshot = serde_json::from_slice(&bytes).expect("snapshot parses");
        assert_eq!(back.shards.len(), 2);
    }

    pub(super) fn from_origin(node: u64, seq: u64) -> AuditCommand {
        from_fqdn(&format!("node-{node}.example"), seq)
    }

    pub(super) fn from_fqdn(fqdn: &str, seq: u64) -> AuditCommand {
        from_incarnation(fqdn, 1, seq)
    }

    pub(super) fn from_incarnation(fqdn: &str, incarnation: u64, seq: u64) -> AuditCommand {
        let node = 0;
        AuditCommand::AppendEventFrom {
            origin_node: fqdn.to_owned(),
            origin_incarnation: incarnation,
            origin_seq: seq,
            tenant_id: None,
            event_type: "AdminAction".into(),
            actor: "a".into(),
            description: format!("{node}/{seq}"),
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(node),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
        }
    }

    /// D29a (adversary review of D29a-iii): a forwarded record proposed
    /// twice is applied once, also after a snapshot round trip, while the
    /// same `origin_seq` from another node is a different record.
    #[test]
    fn a_record_proposed_twice_is_applied_once() {
        let mut inner = AuditSmInner::new();
        assert!(inner.apply_command(&from_origin(2, 7)));
        assert!(
            !inner.apply_command(&from_origin(2, 7)),
            "duplicate applied"
        );
        assert!(inner.apply_command(&from_origin(3, 7)));
        assert_eq!(inner.event_count, 2);

        let snap = AuditSnapshot {
            event_count: inner.event_count,
            shards: inner.shards.clone(),
            origins: inner.origins.clone(),
            operations: inner.operations.clone(),
            ages: inner.ages.clone(),
        };
        let bytes = serde_json::to_vec(&snap).expect("serializes");
        let back: AuditSnapshot = serde_json::from_slice(&bytes).expect("parses");
        let mut restored = AuditSmInner::new();
        restored.event_count = back.event_count;
        restored.shards = back.shards;
        restored.origins = back.origins;
        assert!(
            !restored.apply_command(&from_origin(2, 7)),
            "a snapshot forgot the idempotency window"
        );
        assert_eq!(restored.event_count, 2);
    }

    /// D39e: the origin is the authenticated FQDN, as key and as record. It
    /// is set only at apply, shown in a query (D32c) and left out of a
    /// tenant export (D39d).
    #[test]
    fn the_origin_fqdn_keys_the_window_and_is_recorded_but_not_exported() {
        let tenant = [7u8; 16];
        let mut inner = AuditSmInner::new();
        let mut cmd = from_fqdn("storage-1.example", 1);
        if let AuditCommand::AppendEventFrom { tenant_id, .. } = &mut cmd {
            *tenant_id = Some(tenant);
        }
        assert!(inner.apply_command(&cmd));
        assert!(
            !inner.apply_command(&cmd),
            "the same FQDN and seq is a retry"
        );
        assert!(
            inner.apply_command(&from_fqdn("storage-2.example", 1)),
            "another FQDN with the same seq is another record"
        );
        let org = OrgId(uuid::Uuid::from_bytes(tenant));
        let seen = inner.query(&AuditQuery {
            tenant_id: Some(org),
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        });
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].origin_node.as_deref(), Some("storage-1.example"));
        let exported = inner.tenant_export(org);
        assert_eq!(exported.len(), 1);
        assert_eq!(
            exported[0].origin_node, None,
            "a tenant export omits origin_node"
        );
        // A local append carries no origin.
        assert!(inner.apply_command(&AuditCommand::AppendEvent {
            tenant_id: None,
            event_type: "AdminAction".into(),
            actor: "a".into(),
            description: "local".into(),
        }));
        let system = inner.query(&AuditQuery {
            tenant_id: None,
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        });
        assert!(system
            .iter()
            .any(|e| e.description == "local" && e.origin_node.is_none()));
    }

    /// S3c review F3: a node re-imaged under the same FQDN is a new
    /// incarnation with its own window. Its numbers restart, and are not
    /// taken as retries of the old install's; each window still dedupes.
    #[test]
    fn a_reimaged_origin_has_its_own_window() {
        let mut inner = AuditSmInner::new();
        assert!(inner.apply_command(&from_incarnation("n.example", 11, 5)));
        assert!(
            inner.apply_command(&from_incarnation("n.example", 22, 5)),
            "the re-imaged node's first record was taken as a retry"
        );
        assert!(!inner.apply_command(&from_incarnation("n.example", 22, 5)));
        assert!(!inner.apply_command(&from_incarnation("n.example", 11, 5)));
    }

    /// At most `MAX_INCARNATIONS` windows per FQDN, the oldest first-seen
    /// evicted, so a voter cannot grow the leader's memory by rotating
    /// incarnations.
    #[test]
    fn incarnations_per_origin_are_capped_oldest_first() {
        let mut inner = AuditSmInner::new();
        for inc in 1..=(MAX_INCARNATIONS as u64 + 1) {
            assert!(inner.apply_command(&from_incarnation("n.example", inc, 1)));
        }
        assert_eq!(inner.origins["n.example"].len(), MAX_INCARNATIONS);
        assert!(
            inner.apply_command(&from_incarnation("n.example", 1, 1)),
            "the oldest incarnation was not the one evicted"
        );
        assert!(
            !inner.apply_command(&from_incarnation(
                "n.example",
                MAX_INCARNATIONS as u64 + 1,
                1
            )),
            "the newest incarnation was evicted"
        );
    }

    /// The window is bounded per origin, and a snapshot written before it
    /// existed still parses.
    #[test]
    fn the_origin_window_is_bounded_and_old_snapshots_parse() {
        let mut inner = AuditSmInner::new();
        for seq in 0..(ORIGIN_WINDOW as u64 + 10) {
            inner.apply_command(&from_origin(2, seq));
        }
        assert_eq!(inner.origins["node-2.example"][0].1.len(), ORIGIN_WINDOW);
        let old = br#"{"event_count":0,"shards":[]}"#;
        let back: AuditSnapshot = serde_json::from_slice(old).expect("old snapshot parses");
        assert!(back.origins.is_empty());
    }

    /// The new variant keeps postcard discriminant 2, so persisted logs of
    /// the first two still decode.
    #[test]
    fn the_origin_variant_is_discriminant_two() {
        let bytes = postcard::to_stdvec(&from_origin(2, 7)).expect("encode");
        assert_eq!(bytes[0], 2);
    }

    /// Every event type survives the replicated path: encoded by the
    /// store, decoded by the state machine. The match is exhaustive, so a
    /// new variant cannot be added without listing it here.
    #[test]
    fn every_event_type_survives_replication() {
        use crate::raft_store::RaftAuditStore;
        fn listed(t: &AuditEventType) -> bool {
            match t {
                AuditEventType::KeyGeneration
                | AuditEventType::KeyRotation
                | AuditEventType::KeyDestruction
                | AuditEventType::KeyAccess
                | AuditEventType::ReEncryption
                | AuditEventType::DataRead
                | AuditEventType::DataWrite
                | AuditEventType::DataDelete
                | AuditEventType::AuthSuccess
                | AuditEventType::AuthFailure
                | AuditEventType::TenantLifecycle
                | AuditEventType::AdminAction
                | AuditEventType::PolicyChange
                | AuditEventType::MaintenanceMode
                | AuditEventType::AdvisoryWorkflow
                | AuditEventType::AdvisoryHint
                | AuditEventType::AdvisoryBudgetExceeded
                | AuditEventType::SecurityDowngradeEnabled
                | AuditEventType::NativeLease => true,
            }
        }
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
        for t in &all {
            assert!(listed(t));
            let s = RaftAuditStore::event_type_to_str_pub(t);
            assert_eq!(&event_type_from_str(s), t, "{s} decodes to another type");
        }
    }

    /// D29a-i: a built snapshot is on disk before the builder returns, and
    /// an empty machine (a restart) offers it back, so the events behind a
    /// purge survive (I-A1).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_built_audit_snapshot_survives_a_restart() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let path = dir.path().join("audit.snapshot");
        let mut a = AuditSmInner::new();
        a.apply_command(&AuditCommand::AppendEvent {
            tenant_id: Some([7u8; 16]),
            event_type: "NativeLease".into(),
            actor: "spiffe://kiseki/tenant/t".into(),
            description: "AcquireLease granted".into(),
        });
        a.last_applied_log = Some(openraft::LogId::new(
            <openraft::alias::CommittedLeaderIdOf<C> as openraft::vote::RaftLeaderId>::new(1, 1),
            1,
        ));
        let mut sm_a = AuditStateMachine::new(Arc::new(std::sync::Mutex::new(a)))
            .with_snapshot_path(path.clone());
        let built = sm_a.build_snapshot().await.expect("build_snapshot");
        assert!(path.exists(), "persisted before the builder returns");

        let restarted_inner = Arc::new(std::sync::Mutex::new(AuditSmInner::new()));
        let mut restarted =
            AuditStateMachine::new(Arc::clone(&restarted_inner)).with_snapshot_path(path);
        let offered = restarted
            .get_current_snapshot()
            .await
            .unwrap()
            .expect("the persisted snapshot");
        assert_eq!(offered.meta.last_log_id, built.meta.last_log_id);
        restarted
            .install_snapshot(&offered.meta, offered.snapshot)
            .await
            .expect("install");
        assert_eq!(lock(&restarted_inner).event_count, 1);
    }

    /// D29a: a member restored from a built snapshot still refuses a
    /// duplicate origin key, through the real build/install path.
    #[tokio::test]
    async fn an_installed_snapshot_keeps_the_idempotency_window() {
        let mut a = AuditSmInner::new();
        assert!(a.apply_command(&super::snapshot_tests::from_origin(2, 7)));
        a.last_applied_log = Some(openraft::LogId::new(
            <openraft::alias::CommittedLeaderIdOf<C> as openraft::vote::RaftLeaderId>::new(1, 1),
            1,
        ));
        let mut sm_a = AuditStateMachine::new(Arc::new(std::sync::Mutex::new(a)));
        let built = sm_a.build_snapshot().await.expect("build_snapshot");

        let restored_inner = Arc::new(std::sync::Mutex::new(AuditSmInner::new()));
        let mut restored = AuditStateMachine::new(Arc::clone(&restored_inner));
        restored
            .install_snapshot(&built.meta, built.snapshot)
            .await
            .expect("install");
        let mut inner = lock(&restored_inner);
        assert!(
            !inner.apply_command(&super::snapshot_tests::from_origin(2, 7)),
            "the installed snapshot forgot the idempotency window"
        );
        assert_eq!(inner.event_count, 1);
    }

    /// `I-A8`: a node that was given a snapshot goes by the same marks, limits, tags and horizons
    /// as the others, or it would keep or lose what they do not. One that has none yet is read.
    #[tokio::test]
    async fn an_installed_snapshot_keeps_the_age_of_events() {
        use crate::operations::ledger::removal::tests::{at, day, ledger};
        use crate::operations::tests::tenant;
        use crate::raft::Age;
        let mut a = AuditSmInner::new();
        a.operations = ledger(Vec::new());
        for n in [1, 2] {
            assert!(a.apply_command(&super::snapshot_tests::from_origin(2, n)));
            a.operations = at(&a.operations, day(n * 1000));
            let at_ms = day(n * 1000);
            assert!(a.age(&Age::Mark { at_ms }));
        }
        let first = a.removable_events(day(2000));
        assert!(a.age(&Age::Remove(first[0])));
        assert!(a.age(&Age::Hipaa(vec![tenant(1)])));
        let kept_ms = day(90);
        assert!(a.age(&Age::Keep { kept_ms }));
        let (ages, stream) = (a.ages.clone(), a.shards[&ShardKey::System].clone());
        let mut from = AuditStateMachine::new(Arc::new(std::sync::Mutex::new(a)));
        let built = from.build_snapshot().await.expect("build_snapshot");
        let mut old: serde_json::Value = serde_json::from_slice(built.snapshot.get_ref()).unwrap();

        let inner = Arc::new(std::sync::Mutex::new(AuditSmInner::new()));
        let mut to = AuditStateMachine::new(Arc::clone(&inner));
        let installed = to.install_snapshot(&built.meta, built.snapshot).await;
        installed.expect("install");
        let again = to.get_current_snapshot().await.expect("current");
        assert!(again.is_none(), "it has applied nothing");
        let inner = lock(&inner);
        assert_eq!(
            (&inner.ages, inner.last_mark_ms() > day(2000)),
            (&ages, true)
        );
        let restored = &inner.shards[&ShardKey::System];
        assert_eq!(restored.marks, stream.marks);
        assert_eq!(
            (restored.marks.len(), restored.horizon_ms),
            (1, stream.horizon_ms)
        );
        assert!(stream.horizon_ms > day(1000));

        old.as_object_mut().unwrap().remove("ages");
        for shard in old["shards"].as_array_mut().unwrap() {
            let shard = shard[1].as_object_mut().unwrap();
            assert!(shard.remove("marks").is_some() && shard.remove("horizon_ms").is_some());
        }
        let old: AuditSnapshot = serde_json::from_value(old).expect("from before there were any");
        assert_eq!(old.ages, Ages::default());
        assert!(old.shards[&ShardKey::System].marks.is_empty());
    }

    /// 2d-1 review F9: a snapshot's data and its meta come from one state.
    /// An applier thread applies one event per log index, each under the
    /// lock as `apply` does; snapshots are built meanwhile. A build that
    /// reads its meta in a second lock acquisition pairs an event count
    /// with a later index, a torn snapshot, which this catches.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_snapshot_is_never_torn_by_a_concurrent_apply() {
        const ENTRIES: u64 = 20_000;
        let inner = Arc::new(std::sync::Mutex::new(AuditSmInner::new()));
        let applier = {
            let inner = Arc::clone(&inner);
            std::thread::spawn(move || {
                for i in 1..=ENTRIES {
                    let mut g = lock(&inner);
                    g.last_applied_log = Some(openraft::LogId::new(
                        <openraft::alias::CommittedLeaderIdOf<C> as openraft::vote::RaftLeaderId>::new(1, 1),
                        i,
                    ));
                    g.apply_command(&AuditCommand::AppendEvent {
                        tenant_id: None,
                        event_type: "AdminAction".into(),
                        actor: "a".into(),
                        description: "d".into(),
                    });
                }
            })
        };
        let mut sm = AuditStateMachine::new(Arc::clone(&inner));
        let mut builds = 0u32;
        while !applier.is_finished() {
            let built = sm.build_snapshot().await.expect("build_snapshot");
            let snap: AuditSnapshot =
                serde_json::from_slice(built.snapshot.get_ref()).expect("snapshot parses");
            let index = built
                .meta
                .last_log_id
                .as_ref()
                .map_or(0, openraft::LogId::index);
            assert_eq!(
                snap.event_count, index,
                "torn snapshot: {} events under last_log_id {index}",
                snap.event_count
            );
            builds += 1;
        }
        applier.join().expect("applier");
        assert!(builds > 0, "no snapshot was built while applying");
    }

    /// I-A1 on the shipped path: the replicated state machine takes each
    /// sequence from the verified kernel, which saturates at `u64::MAX` and
    /// reuses the tip there. Before this the state machine computed
    /// `tip + 1` itself, so the kernel was off the server's path after
    /// 2d-3c, and a tip at `u64::MAX` overflowed.
    #[test]
    fn the_state_machine_takes_its_sequence_from_the_kernel() {
        let mut inner = AuditSmInner::new();
        let append = |inner: &mut AuditSmInner| {
            inner.apply_command(&AuditCommand::AppendEvent {
                tenant_id: None,
                event_type: "AdminAction".into(),
                actor: "a".into(),
                description: "d".into(),
            })
        };
        append(&mut inner);
        append(&mut inner);
        let seqs: Vec<u64> = inner.shards[&ShardKey::System]
            .events
            .iter()
            .map(|e| e.sequence.0)
            .collect();
        assert_eq!(seqs, vec![1, 2]);

        inner
            .shards
            .get_mut(&ShardKey::System)
            .expect("system shard")
            .tip = SequenceNumber(u64::MAX);
        append(&mut inner);
        let last = inner.shards[&ShardKey::System]
            .events
            .last()
            .expect("appended")
            .sequence
            .0;
        assert_eq!(
            last,
            crate::audit_policy_kernel::next_audit_sequence(u64::MAX),
            "the sequence must be the kernel's"
        );
    }
}
