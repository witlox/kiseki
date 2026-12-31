//! What an admin has set about the splits that the cluster makes by itself (`I-L6`, `I-L11`;
//! ADR-033 §3b).

use kiseki_audit::{audit_text, AuditText};
use serde::{Deserialize, Serialize};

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

    /// Also on a node that gets it with a snapshot.
    #[tokio::test]
    async fn what_is_set_stays_after_a_snapshot() {
        use crate::cluster_control::state_machine::ControlStateMachine;
        use crate::cluster_control::{ControlCommand, ControlResponse};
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
        let taken = from.build_snapshot().await.unwrap();
        let mut to = ControlStateMachine::new();
        let installed = to.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.unwrap();
        let there = to.topology().await.by_itself;
        assert!(!there.is_on());
        assert_eq!(there.limits().writes, 1 << 20);
        assert_eq!(there, from.topology().await.by_itself);
    }
}
