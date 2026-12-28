//! When the voters of a group last changed, as this node's Raft log has it.
//!
//! Whoever counts copies of a write by the voters it knows has to hear of a
//! newer membership (ADR-047 R3-13). Raft's metrics are no source for that: a
//! node can have helped to commit a change that they do not show yet. So the log
//! store notes a change before it stores the entry, and thus before Raft can
//! count this node for it.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use openraft::alias::LogIdOf;
use openraft::entry::{RaftEntry, RaftPayload};
use openraft::RaftTypeConfig;

/// A change: its entry, and the voters after it (two sets while it is joint).
type Change<C> = (LogIdOf<C>, Vec<BTreeSet<<C as RaftTypeConfig>::NodeId>>);

/// The changes of a group's voters. Clones share them.
#[derive(Debug)]
pub struct VoterChanges<C: RaftTypeConfig> {
    known: Arc<Mutex<Known<C>>>,
}

#[derive(Debug)]
struct Known<C: RaftTypeConfig> {
    /// The membership of the newest snapshot. It is committed, so it stays
    /// whatever becomes of the log.
    snapshot: Option<LogIdOf<C>>,
    /// Those in the log, oldest first. They are few, so none is dropped before
    /// the node stops.
    log: Vec<Change<C>>,
}

impl<C: RaftTypeConfig> Clone for VoterChanges<C> {
    fn clone(&self) -> Self {
        Self {
            known: Arc::clone(&self.known),
        }
    }
}

impl<C: RaftTypeConfig> Default for VoterChanges<C> {
    fn default() -> Self {
        let nothing = Known {
            snapshot: None,
            log: Vec::new(),
        };
        Self {
            known: Arc::new(Mutex::new(nothing)),
        }
    }
}

impl<C: RaftTypeConfig> VoterChanges<C> {
    /// The entry that last changed the voters, committed or not.
    #[must_use]
    pub fn newest(&self) -> Option<LogIdOf<C>> {
        let known = self.known();
        let in_log = known.log.last().map(|(id, _)| id);
        in_log.max(known.snapshot.as_ref()).cloned()
    }

    /// A snapshot is or was installed whose membership is that of entry `id`.
    pub fn installed(&self, id: LogIdOf<C>) {
        let snapshot = &mut self.known().snapshot;
        *snapshot = snapshot.take().max(Some(id));
    }

    /// These entries are about to be stored. They replace what the log has from
    /// the first of them on.
    pub(crate) fn before_append(&self, entries: &[C::Entry]) {
        let Some(first) = entries.first() else {
            return;
        };
        let log = &mut self.known().log;
        log.retain(|(id, _)| id.index < first.index());
        for entry in entries {
            let Some(membership) = entry.get_membership() else {
                continue;
            };
            // An entry that only adds a learner changes no voter.
            let voters = membership.get_joint_config();
            if log.last().is_none_or(|(_, before)| before != voters) {
                log.push((entry.log_id(), voters.clone()));
            }
        }
    }

    /// The log ends at `last` now.
    pub(crate) fn after_truncate(&self, last: Option<u64>) {
        self.known().log.retain(|(id, _)| Some(id.index) <= last);
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known<C>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
