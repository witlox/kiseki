//! What admins have set about the splits and merges that the cluster makes by itself (`I-L6`,
//! `I-L11`, ADR-033 §3b; `I-L13`, ADR-034 §4a).

use std::sync::Arc;

use kiseki_audit::{audit_text, AuditText};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::kept_shards::KeptShards;
use serde::{Deserialize, Serialize};
use tonic::Status;

use super::commands::ControlCommand;
use super::current::CATCH_UP_WAIT;
use super::hold_registry::ControlRaftRegistry;
use super::read_pins::NOT_THERE;
use super::store::OpenRaftControlStore;

/// From when on a shard is split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitLimits {
    /// Rows: objects, directories, and versions that are kept.
    pub objects: u64,
    /// Of objects that are small enough for the log.
    pub bytes: u64,
    /// What the log takes in a second, in bytes.
    pub writes: u64,
    /// So many rows a namespace needs before it is split because of the number of nodes.
    pub floor_from: u64,
}

impl Default for SplitLimits {
    fn default() -> Self {
        Self {
            objects: 1_000_000,
            bytes: 10 << 30,
            writes: 8 << 20,
            floor_from: 100_000,
        }
    }
}

/// With more rows a shard is not split by itself: the reads of its namespace would stop for half
/// a minute (measured, ADR-033 §3b).
pub(crate) const TOO_LARGE: u64 = 4_000_000;

/// No limit is higher: from there to [`TOO_LARGE`] a shard needs time in which it can be split.
const HIGHEST: u64 = TOO_LARGE / 2;

/// What is changed: `None` stays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub on: Option<bool>,
    pub objects: Option<u64>,
    pub bytes: Option<u64>,
    pub writes: Option<u64>,
    pub floor_from: Option<u64>,
}

impl Change {
    /// For the audit log.
    pub(crate) fn as_text(&self) -> AuditText {
        let mut text = audit_text!["SetSplitsByItself"];
        if let Some(on) = self.on {
            text = audit_text![text, if on { ", on" } else { ", off" }];
        }
        for (what, set) in [
            (", objects=", self.objects),
            (", bytes=", self.bytes),
            (", writes=", self.writes),
            (", floor-from=", self.floor_from),
        ] {
            if let Some(set) = set {
                text = audit_text![text, what, set];
            }
        }
        text
    }
}

/// What is set. What is not has its default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByItself {
    off: bool,
    objects: Option<u64>,
    bytes: Option<u64>,
    writes: Option<u64>,
    floor_from: Option<u64>,
}

impl ByItself {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn is_on(&self) -> bool {
        !self.off
    }

    pub fn limits(&self) -> SplitLimits {
        let usual = SplitLimits::default();
        SplitLimits {
            objects: self.objects.unwrap_or(usual.objects),
            bytes: self.bytes.unwrap_or(usual.bytes),
            writes: self.writes.unwrap_or(usual.writes),
            floor_from: self.floor_from.unwrap_or(usual.floor_from),
        }
    }

    /// All of `change` or, with an error, nothing. A limit that is too low would cut a shard
    /// into as many as there may be, and 0 is one that every shard is over.
    pub(super) fn set(&mut self, change: Change) -> Result<(), String> {
        let usual = SplitLimits::default();
        for (what, set, usual) in [
            ("objects", change.objects, usual.objects),
            ("bytes", change.bytes, usual.bytes),
            ("writes", change.writes, usual.writes),
            ("floor-from", change.floor_from, usual.floor_from),
        ] {
            let least = usual / 100;
            if set.is_some_and(|set| set < least) {
                return Err(format!("{what} may not be less than {least}"));
            }
        }
        if change.objects.is_some_and(|set| set > HIGHEST) {
            return Err(format!("objects may not be more than {HIGHEST}"));
        }
        self.off = change.on.map_or(self.off, |on| !on);
        self.objects = change.objects.or(self.objects);
        self.bytes = change.bytes.or(self.bytes);
        self.writes = change.writes.or(self.writes);
        self.floor_from = change.floor_from.or(self.floor_from);
        Ok(())
    }
}

/// Where a split ceiling is a quarter, as in the proven rule (`I-L13`).
const BELOW_PCT: u8 = 25;
/// A shard that a merge fills to more would soon be split again.
const HIGHEST_BELOW_PCT: u8 = 50;
const AFTER_HOURS: u16 = 24;
const LONGEST_AFTER_HOURS: u16 = 720;

/// What is set about the merges that the cluster makes by itself (`I-L13`; ADR-034 §4a). What is
/// not has its default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Merging {
    below_pct: Option<u8>,
    after_hours: Option<u16>,
    /// What tenants' admins have set for their namespaces.
    #[serde(default)]
    kept: std::collections::BTreeMap<uuid::Uuid, u8>,
}

impl Merging {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Two shards are merged if both together are below so many per cent of each split ceiling. 0:
    /// none are.
    pub fn below_pct(&self) -> u8 {
        self.below_pct.unwrap_or(BELOW_PCT)
    }

    /// And have been for so long.
    pub fn after_hours(&self) -> u16 {
        self.after_hours.unwrap_or(AFTER_HOURS)
    }

    /// What the tenant's admin has set for `namespace`.
    pub(crate) fn kept(&self, namespace: NamespaceId) -> Option<u8> {
        self.kept.get(&namespace.0).copied()
    }

    /// What counts in `namespace`: the lower of the two, so that a tenant can only have fewer
    /// merges than the cluster makes.
    pub(crate) fn below_pct_in(&self, namespace: NamespaceId) -> u8 {
        let kept = self.kept(namespace).unwrap_or(u8::MAX);
        self.below_pct().min(kept)
    }

    /// Both or, with an error, nothing. `None` stays.
    pub(super) fn set(
        &mut self,
        below_pct: Option<u8>,
        after_hours: Option<u16>,
    ) -> Result<(), String> {
        if below_pct.is_some_and(|set| set > HIGHEST_BELOW_PCT) {
            return Err(format!("below may not be more than {HIGHEST_BELOW_PCT}"));
        }
        if after_hours.is_some_and(|set| !(1..=LONGEST_AFTER_HOURS).contains(&set)) {
            return Err(format!("after may be 1 to {LONGEST_AFTER_HOURS} hours"));
        }
        self.below_pct = below_pct.or(self.below_pct);
        self.after_hours = after_hours.or(self.after_hours);
        Ok(())
    }

    /// `None`: what the cluster has set counts alone.
    pub(super) fn keep(&mut self, namespace: NamespaceId, below_pct: Option<u8>) {
        match below_pct {
            Some(set) => self.kept.insert(namespace.0, set),
            None => self.kept.remove(&namespace.0),
        };
    }
}

/// For the audit log.
pub(crate) fn merging_as_text(below_pct: Option<u8>, after_hours: Option<u16>) -> AuditText {
    let mut text = audit_text!["SetMergesByItself"];
    if let Some(set) = below_pct {
        text = audit_text![text, ", below=", u64::from(set)];
    }
    if let Some(set) = after_hours {
        text = audit_text![text, ", after=", u64::from(set)];
    }
    text
}

/// [`KeptShards`] over this node's control-plane Raft.
pub(crate) struct KeptAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl KeptShards for KeptAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn of(&self, tenant: OrgId, namespace: NamespaceId) -> Result<Option<u8>, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        let kept = self.store.state().kept_shards(tenant, namespace).await;
        kept.ok_or_else(|| Status::failed_precondition(NOT_THERE))
    }

    async fn keep(
        &self,
        tenant_id: OrgId,
        namespace: NamespaceId,
        below_pct: Option<u8>,
    ) -> Result<(), Status> {
        let cmd = ControlCommand::KeepShards {
            tenant_id,
            namespace,
            below_pct,
        };
        self.registry.at_leader("KeepShards", cmd).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_not_set_has_its_default_and_no_limit_is_next_to_nothing() {
        let mut set = ByItself::default();
        assert!(set.is_on());
        assert_eq!(set.limits(), SplitLimits::default());
        let mut change = Change {
            on: Some(false),
            objects: Some(10_000),
            ..Change::default()
        };
        set.set(change).unwrap();
        assert!(!set.is_on());
        assert_eq!(set.limits().objects, 10_000);
        assert_eq!(set.limits().bytes, SplitLimits::default().bytes);
        let before = set;
        change.on = Some(true);
        change.floor_from = Some(999);
        let refused = set.set(change).unwrap_err();
        assert_eq!(refused, "floor-from may not be less than 1000");
        assert_eq!(set, before, "nothing of it");
        for change in [
            Change {
                objects: Some(2_000_001),
                ..Change::default()
            },
            Change {
                objects: Some(0),
                ..Change::default()
            },
            Change {
                bytes: Some(0),
                ..Change::default()
            },
            Change {
                writes: Some(0),
                ..Change::default()
            },
        ] {
            assert!(set.set(change).is_err());
        }
        set.set(Change {
            on: Some(true),
            ..Change::default()
        })
        .unwrap();
        assert!(set.is_on());
        assert_eq!(set.limits().objects, 10_000, "that stays");
        set.set(Change {
            objects: Some(2_000_000),
            ..Change::default()
        })
        .unwrap();
        assert_eq!(set.limits().objects, 2_000_000);
    }

    /// `I-L13`: the lower one of what the cluster admin and the tenant's admin have set counts.
    #[test]
    fn merges_have_a_threshold_that_a_tenant_can_only_lower() {
        let ns = NamespaceId(uuid::Uuid::from_u128(1));
        let mut set = Merging::default();
        assert!(set.is_default());
        let now = |set: &Merging| (set.below_pct(), set.after_hours(), set.below_pct_in(ns));
        assert_eq!(now(&set), (25, 24, 25));
        for (below, after) in [(Some(51), None), (Some(10), Some(0)), (Some(10), Some(721))] {
            set.set(below, after).unwrap_err();
            assert_eq!(now(&set), (25, 24, 25), "nothing of it");
        }
        set.set(Some(50), None).unwrap();
        set.set(None, Some(720)).unwrap();
        assert_eq!(now(&set), (50, 720, 50));
        for (kept, counts) in [(Some(0), 0), (Some(7), 7), (Some(50), 50), (None, 50)] {
            set.keep(ns, kept);
            assert_eq!((set.kept(ns), set.below_pct_in(ns)), (kept, counts));
        }
        set.keep(ns, Some(30));
        let beside = NamespaceId(uuid::Uuid::from_u128(2));
        assert_eq!(set.below_pct_in(beside), 50);
        set.set(Some(20), Some(1)).unwrap();
        assert_eq!(now(&set), (20, 1, 20));
        assert_eq!(set.kept(ns), Some(30), "that stays as it was set");
        set.set(Some(0), None).unwrap();
        assert_eq!(now(&set), (0, 1, 0));
        let said = [(Some(3), Some(4)), (None, None)];
        let said = said.map(|(a, b)| merging_as_text(a, b).to_string());
        assert_eq!(
            said,
            ["SetMergesByItself, below=3, after=4", "SetMergesByItself"]
        );
    }

    /// What a tenant's admin keeps is in the control plane, for its own namespaces only.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tenants_admin_keeps_shards_of_its_own_namespaces_only() {
        use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
        let made = access_keys_from(Arc::default()).await;
        let admin = KeptAdmin {
            registry: made.registry,
            store: made.store,
        };
        let ns = NamespaceId(uuid::Uuid::from_u128(5));
        let create = ControlCommand::CreateNamespace {
            namespace_id: ns.0.to_string(),
            tenant_id: TENANT,
            shards: Vec::new(),
            fidelity: super::super::commands::NamespaceFidelity::default(),
        };
        admin.registry.create_namespace(create).await.unwrap();
        admin.ready().await.unwrap();
        for below_pct in [Some(0), None, Some(7)] {
            admin.keep(TENANT, ns, below_pct).await.unwrap();
            assert_eq!(admin.of(TENANT, ns).await.unwrap(), below_pct);
        }
        let nowhere = NamespaceId(uuid::Uuid::from_u128(6));
        for (tenant, ns) in [(OTHER, ns), (TENANT, nowhere)] {
            let refused = [
                admin.keep(tenant, ns, Some(50)).await.unwrap_err(),
                admin.of(tenant, ns).await.unwrap_err(),
            ];
            for refused in refused {
                assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
                assert!(refused.message().contains(NOT_THERE), "{refused}");
            }
        }
        let map = admin.store.state().topology().await;
        assert_eq!((map.merging.kept(ns), map.nodes), (Some(7), 1));
    }

    /// Also on a node that gets it with a snapshot.
    #[tokio::test]
    async fn what_is_set_stays_after_a_snapshot() {
        use crate::cluster_control::state_machine::ControlStateMachine;
        use crate::cluster_control::{ControlCommand, ControlResponse};
        use kiseki_control::first_shards::Bounds;
        use openraft::storage::{RaftSnapshotBuilder as _, RaftStateMachine as _};
        let mut from = ControlStateMachine::new();
        let change = Change {
            on: Some(false),
            writes: Some(1 << 20),
            ..Change::default()
        };
        let set = ControlCommand::SetSplitsByItself { change };
        let done = from.apply_for_tests(&set).await;
        assert_eq!(done, ControlResponse::Applied);
        let set = |below_pct| ControlCommand::SetMergesByItself {
            below_pct,
            after_hours: Some(9),
        };
        let done = from.apply_for_tests(&set(Some(5))).await;
        assert_eq!(done, ControlResponse::Applied);
        let refused = from.apply_for_tests(&set(Some(51))).await;
        assert!(matches!(refused, ControlResponse::AccessRejected { .. }));
        // And how many shards a tenant's admin may ask for (`I-L10`). An older node takes the snapshot
        // while there are none.
        let without = from.build_snapshot().await.unwrap().snapshot.into_inner();
        assert!(!String::from_utf8(without).unwrap().contains("shard_bounds"));
        let of = |n| kiseki_common::ids::OrgId(uuid::Uuid::from_u128(n));
        let bounds = |tenant_id, max| ControlCommand::SetShardBounds {
            tenant_id,
            bounds: Some(Bounds { min: 2, max }),
        };
        for cmd in [bounds(of(1), 9), bounds(of(2), 8), bounds(of(2), 64)] {
            let done = from.apply_for_tests(&cmd).await;
            assert_eq!(done, ControlResponse::Applied);
        }
        let refused = from.apply_for_tests(&bounds(of(1), 65)).await;
        assert!(matches!(refused, ControlResponse::AccessRejected { .. }));
        let taken = from.build_snapshot().await.unwrap();
        let mut to = ControlStateMachine::new();
        let installed = to.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.unwrap();
        for (n, max) in [(1, Some(9)), (2, Some(64)), (3, None)] {
            let kept = to.shard_bounds(of(n)).await.map(|bounds| bounds.max);
            assert_eq!(kept, max, "{n}");
        }
        let there = to.topology().await.by_itself;
        assert!(!there.is_on());
        assert_eq!(there.limits().writes, 1 << 20);
        assert_eq!(there, from.topology().await.by_itself);
        let merging = to.topology().await.merging;
        assert_eq!((merging.below_pct(), merging.after_hours()), (5, 9));
        assert_eq!(merging, from.topology().await.merging);
    }
}
