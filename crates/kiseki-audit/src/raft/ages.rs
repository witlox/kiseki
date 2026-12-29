//! When the events of the group's own streams leave the log (`I-A8`, ADR-009 §8).
//!
//! An event's own time is one node's clock, and it may have waited at that node for days. So the
//! group sets a mark about once a day, when its leader and most of the nodes agree what time it
//! is, and an event is as old as the first mark after it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

use super::state_machine::{AuditSmInner, ShardKey, SmShard};
use crate::audit_retention_kernel::{horizon_moves, record_may_leave, retention_has_ended};
use crate::operations::ledger::{Ledger, WINDOW_MS};
use crate::operations::limits::DAY_MS;

/// So long an event is kept if nobody said otherwise.
pub const EVENTS_KEPT_MS: u64 = 365 * DAY_MS;
/// Nobody can say less.
pub const EVENTS_KEPT_LEAST_MS: u64 = 90 * DAY_MS;
/// Six years: those of a tenant to which HIPAA applies.
pub const HIPAA_KEPT_MS: u64 = 2192 * DAY_MS;
/// Nobody can say more: it counts at once for all that is there, and cannot be taken back.
pub const EVENTS_KEPT_MOST_MS: u64 = 3653 * DAY_MS;
/// So many removals are proposed at a time. If there are as many, there may be more.
pub const EVENT_REMOVALS: usize = 64;

/// A command about the age of events. New ones come last: it is stored by position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Age {
    /// All events that are there were taken by now.
    Mark {
        /// By the clock of the leader.
        at_ms: u64,
    },
    /// So long are the events kept that come after this. More counts for all that are there.
    Keep {
        /// From [`EVENTS_KEPT_LEAST_MS`] to [`EVENTS_KEPT_MOST_MS`].
        kept_ms: u64,
    },
    /// HIPAA applies to these tenants. That is never forgotten.
    Hipaa(Vec<OrgId>),
    /// The oldest events of a stream leave.
    Remove(RemoveEvents),
}

/// The events up to a mark leave the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveEvents {
    /// Whose. `None`: the system's.
    pub of: Option<OrgId>,
    /// The time of the first mark of the stream, and its horizon from then on.
    pub to_ms: u64,
    /// By the clock of the leader.
    pub at_ms: u64,
}

/// Why events stay that are past their time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stays {
    /// Somebody has a hold.
    Held,
    /// A receiver would have to have them first.
    Pipeline,
    /// Nothing keeps them: they leave in the next round.
    No,
}

/// Events that are past their time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overdue {
    /// Whose. `None`: the system's.
    pub of: Option<OrgId>,
    /// Since when.
    pub since_ms: u64,
    /// Why they are there.
    pub why: Stays,
    /// Whose hold or receiver it is, or that of one of them.
    pub by: Option<OrgId>,
}

/// What the group's leader has to do about the age of the events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventsDue {
    /// The group was not told of these tenants that HIPAA applies to them.
    pub hipaa: Vec<OrgId>,
    /// A mark is due, and can be set.
    pub may_mark: bool,
    /// These may leave.
    pub removable: Vec<RemoveEvents>,
    /// When the last mark was set. 0: never.
    pub last_mark_ms: u64,
    /// What has been past its time for longest.
    pub overdue: Option<Overdue>,
}

/// The events of a stream up to this number were taken before this time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StreamMark {
    pub(super) last: SequenceNumber,
    pub(super) at_ms: u64,
}

/// What counts for all streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Ages {
    /// So long are events kept that are taken now.
    kept_ms: u64,
    /// The highest that this was since the last mark.
    highest_ms: u64,
    /// So long are those kept that a mark is the first one after.
    marks: BTreeMap<u64, u64>,
    last_mark_ms: u64,
    hipaa: BTreeSet<Uuid>,
}

impl Default for Ages {
    fn default() -> Self {
        Self {
            kept_ms: EVENTS_KEPT_MS,
            highest_ms: EVENTS_KEPT_MS,
            marks: BTreeMap::new(),
            last_mark_ms: 0,
            hipaa: BTreeSet::new(),
        }
    }
}

impl Ages {
    /// For an event of `of` that the mark at `at_ms` is the first one after.
    fn kept(&self, of: Option<OrgId>, at_ms: u64) -> u64 {
        let kept = self.marks.get(&at_ms).copied().unwrap_or(u64::MAX);
        // The system's may matter to any tenant (`I-A2`).
        let hipaa = of.map_or(!self.hipaa.is_empty(), |of| self.hipaa.contains(&of.0));
        if hipaa {
            kept.max(HIPAA_KEPT_MS)
        } else {
            kept
        }
    }
}

const fn tenant(key: &ShardKey) -> Option<OrgId> {
    match key {
        ShardKey::Tenant(id) => Some(OrgId(Uuid::from_bytes(*id))),
        ShardKey::System => None,
    }
}

const fn key(of: Option<OrgId>) -> ShardKey {
    match of {
        Some(of) => ShardKey::Tenant(*of.0.as_bytes()),
        None => ShardKey::System,
    }
}

struct Keepers<'a> {
    ledger: &'a Ledger,
    held: Option<Uuid>,
}

impl Keepers<'_> {
    /// Whose hold keeps the events of `of`, and whose receiver there is.
    fn of(&self, of: Option<OrgId>) -> (Option<Uuid>, Option<Uuid>) {
        let Some(OrgId(of)) = of else {
            // They may be about any tenant. But no tenant's receiver ever gets them.
            return (self.held, None);
        };
        let held = self.ledger.is_held(of).then_some(of);
        (held, self.ledger.has_receiver(of).then_some(of))
    }

    /// Whether the receiver has all events of `of` up to `mark`.
    fn confirmed(&self, of: Option<OrgId>, mark: &StreamMark) -> bool {
        of.is_some_and(|of| mark.last.0 <= self.ledger.events_confirmed(of.0))
    }
}

/// How long somebody counts who handed over a file, or tried to.
const HEARD: Duration = Duration::from_secs(120);

/// What the leader said to the nodes that handed over a file. One whose own clock is behind takes
/// none that is ahead of it, and so the group's time follows that clock, and agrees with it. Then
/// a mark would be set too early (`I-A8`), but the nodes are refused all the time.
#[derive(Default)]
pub(crate) struct Heard(BTreeMap<NodeId, [Option<Instant>; 2]>);

impl Heard {
    /// `node` handed over a file. `is_ahead`: it was refused, for it is ahead of the leader's clock.
    pub(crate) fn hear(&mut self, now: Instant, node: NodeId, is_ahead: bool) {
        self.0.entry(node).or_default()[usize::from(is_ahead)] = Some(now);
    }

    /// Whether more than half of `nodes` were taken lately, and not refused.
    pub(crate) fn agree(&self, now: Instant, nodes: &[NodeId]) -> bool {
        let lately = |at: Option<Instant>| at.is_some_and(|at| now.duration_since(at) < HEARD);
        let agree = nodes.iter().filter(|node| {
            let [taken, ahead] = self.0.get(node).copied().unwrap_or_default();
            lately(taken) && !lately(ahead)
        });
        agree.count() * 2 > nodes.len()
    }
}

impl AuditSmInner {
    /// Carry out a command. `false`, and nothing is changed, if it does not fit what is there.
    pub(crate) fn age(&mut self, age: &Age) -> bool {
        match age {
            Age::Mark { at_ms } => self.mark(*at_ms),
            Age::Keep { kept_ms } => {
                if !(EVENTS_KEPT_LEAST_MS..=EVENTS_KEPT_MOST_MS).contains(kept_ms) {
                    return false;
                }
                let ages = &mut self.ages;
                ages.kept_ms = *kept_ms;
                ages.highest_ms = ages.highest_ms.max(*kept_ms);
                for kept in ages.marks.values_mut() {
                    *kept = (*kept).max(*kept_ms);
                }
                true
            }
            Age::Hipaa(tenants) => {
                self.ages.hipaa.extend(tenants.iter().map(|t| t.0));
                true
            }
            Age::Remove(remove) => self.remove_events(remove),
        }
    }

    /// The time of a mark that is set now, if the leader says `at_ms`.
    fn mark_at(&self, at_ms: u64) -> Option<u64> {
        let reached = self.operations.reached_ms()?;
        let agree = at_ms.abs_diff(reached) <= WINDOW_MS;
        // No event that is there is of a later time.
        let time = at_ms.max(reached).saturating_add(WINDOW_MS);
        let is_due = time >= self.ages.last_mark_ms.saturating_add(DAY_MS);
        (agree && is_due).then_some(time)
    }

    fn mark(&mut self, at_ms: u64) -> bool {
        let Some(time) = self.mark_at(at_ms) else {
            return false;
        };
        let ages = &mut self.ages;
        ages.marks.insert(time, ages.highest_ms);
        ages.highest_ms = ages.kept_ms;
        ages.last_mark_ms = time;
        let mut first = time;
        for stream in self.shards.values_mut() {
            stream.mark(time);
            first = first.min(stream.marks.front().map_or(time, |mark| mark.at_ms));
        }
        // No stream has these any more.
        self.ages.marks = self.ages.marks.split_off(&first);
        true
    }

    /// What keeps the events of a stream from leaving, whatever their age. Looked up once for all.
    fn keepers(&self) -> Keepers<'_> {
        let ledger = &self.operations;
        Keepers {
            ledger,
            held: ledger.any_held(),
        }
    }

    fn may_remove_events(
        &self,
        remove: &RemoveEvents,
        reached: u64,
        keepers: &Keepers<'_>,
    ) -> bool {
        let Some(stream) = self.shards.get(&key(remove.of)) else {
            return false;
        };
        let now = remove.at_ms.min(reached);
        let is_first = stream.marks.front().map(|m| m.at_ms) == Some(remove.to_ms);
        let (held, receiver) = keepers.of(remove.of);
        let kept_ms = self.ages.kept(remove.of, remove.to_ms);
        let ended = retention_has_ended(remove.to_ms, now, kept_ms);
        is_first
            && horizon_moves(
                stream.horizon_ms,
                remove.to_ms,
                self.ages.last_mark_ms,
                // An event is as old as the group says, wherever it waited before (G55).
                0,
                now,
                WINDOW_MS,
            )
            && record_may_leave(
                held.is_some(),
                receiver.is_some(),
                stream
                    .marks
                    .front()
                    .is_some_and(|mark| keepers.confirmed(remove.of, mark)),
                ended,
                false,
                false,
            )
    }

    /// The events leave and the horizon moves: one step.
    fn remove_events(&mut self, remove: &RemoveEvents) -> bool {
        let reached = self.operations.reached_ms();
        let may = |reached| self.may_remove_events(remove, reached, &self.keepers());
        if !reached.is_some_and(may) {
            return false;
        }
        let stream = self.shards.get_mut(&key(remove.of));
        stream.is_some_and(|stream| stream.remove_first(remove.to_ms))
    }

    /// Whether a mark may be set, if the leader says `now_ms`.
    pub(crate) fn may_mark(&self, now_ms: u64) -> bool {
        self.mark_at(now_ms).is_some()
    }

    /// What the leader may propose: of each stream the first that may leave.
    pub(crate) fn removable_events(&self, now_ms: u64) -> Vec<RemoveEvents> {
        let Some(reached) = self.operations.reached_ms() else {
            return Vec::new();
        };
        let keepers = self.keepers();
        let first = self.shards.iter().filter_map(|(key, stream)| {
            Some(RemoveEvents {
                of: tenant(key),
                to_ms: stream.marks.front()?.at_ms,
                at_ms: now_ms,
            })
        });
        let may = first.filter(|remove| self.may_remove_events(remove, reached, &keepers));
        may.take(EVENT_REMOVALS).collect()
    }

    /// Those that have been past their time for longest.
    pub(crate) fn overdue(&self) -> Option<Overdue> {
        let now = self.operations.reached_ms()?;
        let keepers = self.keepers();
        let of_each = self.shards.iter().filter_map(|(key, stream)| {
            let mark = stream.marks.front()?;
            let (of, first) = (tenant(key), mark.at_ms);
            let since_ms = first.saturating_add(self.ages.kept(of, first));
            let (held, receiver) = keepers.of(of);
            let receiver = receiver.filter(|_| !keepers.confirmed(of, mark));
            let (why, by) = match (held, receiver) {
                (Some(by), _) => (Stays::Held, Some(by)),
                (None, Some(by)) => (Stays::Pipeline, Some(by)),
                (None, None) => (Stays::No, None),
            };
            (since_ms <= now).then_some(Overdue {
                of,
                since_ms,
                why,
                by: by.map(OrgId),
            })
        });
        of_each.min_by_key(|overdue| overdue.since_ms)
    }

    /// Events that were taken before this may have left the stream of `of`.
    pub(crate) fn horizon_ms(&self, of: Option<OrgId>) -> u64 {
        self.shards.get(&key(of)).map_or(0, |s| s.horizon_ms)
    }

    pub(crate) const fn last_mark_ms(&self) -> u64 {
        self.ages.last_mark_ms
    }

    pub(crate) const fn events_kept_ms(&self) -> u64 {
        self.ages.kept_ms
    }

    /// Those of `tenants` that the group has not been told of.
    pub(crate) fn not_known_for_hipaa(&self, tenants: &[OrgId]) -> Vec<OrgId> {
        let new = tenants.iter().filter(|t| !self.ages.hipaa.contains(&t.0));
        new.copied().collect()
    }
}

impl SmShard {
    fn mark(&mut self, at_ms: u64) {
        let marked = self.marks.back().map(|mark| mark.last);
        let last = self.events.last().map(|event| event.sequence);
        if let Some(last) = last.filter(|_| marked != last) {
            self.marks.push_back(StreamMark { last, at_ms });
        }
    }

    /// What is before its first mark. The stream stays when it is empty: its numbers go on.
    fn remove_first(&mut self, at_ms: u64) -> bool {
        let Some(mark) = self.marks.pop_front() else {
            return false;
        };
        let stay = self.events.partition_point(|e| e.sequence <= mark.last);
        self.events.drain(..stay);
        self.horizon_ms = at_ms;
        true
    }
}

#[cfg(test)]
pub(super) mod tests;
