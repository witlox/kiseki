//! What the audit group knows of the records of operations: for each node how far it is
//! complete, and for each node and tenant the list of segments. The records are in the
//! segments, but for those that say that a request was begun (`I-A5`, backpressure mode):
//! the group has them itself until a segment has them.
//!
//! It is part of the group's replicated state: the same commands in the same order give
//! the same ledger, and nothing here looks at a clock.

use std::collections::{BTreeMap, BTreeSet};

use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use self::pipeline::{Confirmed, PipelineOf, UpTo, Waiting};
pub use self::removal::{Held, HeldBy, LimitsOf, Remove, Room, REMOVALS, WINDOW_MS};
use super::limits::SetLimits;
use super::record::Record;
use super::recorder::Lost;
use super::ship::{FileId, Gone, HandOver, Position, Remains, Start, Stored};

mod pipeline;
pub(crate) mod removal;

/// So many bytes of records of begun requests are in the group at most: each voter has them
/// in memory.
const BEGUN_MAX: u64 = if cfg!(test) { 4096 } else { 64 << 20 };
/// What a record takes in memory beside its texts, about. It decides what is refused, so it
/// is the same in every version of the server.
const RECORD_SIZE: u64 = 256;
/// The node asks again when it has merged these.
const ROWS_MAX: usize = 64;
/// Two gaps of a tenant at a node with less time between them are one: a tenant that has
/// no room for a month does not fill the ledger with that.
const ONE_GAP_MS: u64 = 600_000;

/// See the module.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    nodes: BTreeMap<u64, OfNode>,
    /// The size of the records of begun requests, for each tenant.
    begun: BTreeMap<Uuid, u64>,
    #[serde(default)]
    limits: removal::AllLimits,
    /// The tenants of which nothing leaves, and since when.
    #[serde(default)]
    holds: BTreeMap<Uuid, removal::Holds>,
    #[serde(default)]
    pipelines: BTreeMap<Uuid, pipeline::Pipeline>,
}

/// What a node handed over.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OfNode {
    last: Option<FileId>,
    /// The place of the last file of each spool that the node had. More than one if a disk
    /// was replaced.
    taken: BTreeMap<Uuid, (u64, u64)>,
    complete_to_ms: u64,
    ended: bool,
    damaged: bool,
    /// The size of its records of begun requests.
    begun: u64,
    /// Records of any tenant that ended then may be lost: the node crashed.
    missing_ms: Vec<(u64, u64)>,
    tenants: BTreeMap<Uuid, OfTenant>,
    /// [`Ledger::gone`] was the last that was said of it.
    #[serde(default)]
    gone: bool,
    #[serde(default)]
    fits: removal::Fits,
    /// It was longer than a window without this group until then.
    #[serde(default)]
    steady_since_ms: u64,
    /// How often something came of a time that it had handed over completely.
    #[serde(default)]
    late: u64,
}

/// What it handed over of one tenant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OfTenant {
    segments: Vec<Stored>,
    lost: Vec<Lost>,
    /// The spool of the last segment, and the last number in it.
    up_to: Option<(Uuid, u64)>,
    #[serde(with = "listed")]
    begun: BTreeMap<(Uuid, u64), Record>,
    /// Records that ended before this have left the log. It only advances.
    #[serde(default)]
    horizon_ms: u64,
    /// The receiver has what ended before this, if the tenant has a pipeline.
    #[serde(default)]
    confirmed_ms: u64,
    /// The receiver goes on without these segments, which cannot be read.
    #[serde(default)]
    given_up: BTreeSet<Uuid>,
}

/// A command to the audit group. New ones come last: it is stored by position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// [`Ledger::hand_over`].
    HandOver(HandOver),
    /// [`Ledger::begun`].
    Begun {
        /// Where.
        node: NodeId,
        /// The spool in which they will be.
        spool: Uuid,
        /// The records.
        records: Vec<Record>,
    },
    /// [`Ledger::merge`].
    Merge {
        /// Who wrote them.
        node: NodeId,
        /// The segments.
        from: Vec<CompositionId>,
        /// What takes their place.
        into: Stored,
    },
    /// [`Ledger::gone`].
    Gone(Gone),
    /// [`Ledger::remove`].
    Remove(Remove),
    /// What a node has for its records.
    Room {
        /// Which.
        node: NodeId,
        /// For records that are made from then on, or from now on if it is more.
        at_ms: u64,
        /// What.
        room: Room,
    },
    /// How long records are kept.
    Limits {
        /// Whose.
        of: LimitsOf,
        /// For records that are made from then on, or from now on if it is a higher one.
        at_ms: u64,
        /// To what.
        to: SetLimits,
    },
    /// Nothing of a tenant leaves any more, or it may again.
    Hold {
        /// Whose.
        tenant: OrgId,
        /// Who says so. Each lifts their own only.
        by: HeldBy,
        /// Since when. `None` lifts it.
        since_ms: Option<u64>,
    },
    /// [`Self::HandOver`], and when that was.
    Taken {
        /// What.
        file: HandOver,
        /// By the clock of the leader.
        at_ms: u64,
    },
    /// Nothing of a tenant leaves before its receiver has it, or that is over.
    Pipeline {
        /// Whose.
        tenant: OrgId,
        /// Which of the two.
        on: bool,
        /// The [`PipelineOf::generation`] that whoever asks has seen. A command that comes late does nothing to
        /// a later pipeline.
        after: u64,
    },
    /// The receiver has these.
    Confirm {
        /// Whose.
        tenant: OrgId,
        /// Which [`PipelineOf::generation`] it speaks of.
        generation: u64,
        /// One for each node.
        of: Vec<UpTo>,
        /// When, and who says so.
        by: Confirmed,
    },
    /// The receiver goes on without a segment, which stays where it is.
    GiveUp {
        /// Whose.
        tenant: OrgId,
        /// Who wrote it.
        node: NodeId,
        /// Which.
        segment: CompositionId,
        /// Which [`PipelineOf::generation`] goes on without it.
        generation: u64,
    },
    /// As [`Self::Confirm`], with the events of the tenant's own stream. The ledger does not know
    /// how far that is: see `raft/receiver.rs`.
    Received {
        /// Whose.
        tenant: OrgId,
        /// Which [`PipelineOf::generation`] it speaks of.
        generation: u64,
        /// One for each node.
        of: Vec<UpTo>,
        /// It has the events up to this number.
        events: u64,
        /// When, and who says so.
        by: Confirmed,
    },
}

impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HandOver(file) | Self::Taken { file, .. } => {
                write!(f, "file {:?} of node {}", file.file, file.node.0)
            }
            Self::Begun { node, records, .. } => {
                write!(f, "{} begun at node {}", records.len(), node.0)
            }
            Self::Merge { node, from, .. } => {
                write!(f, "{} segments of node {} merged", from.len(), node.0)
            }
            Self::Gone(gone) => write!(f, "node {} is gone", gone.node.0),
            Self::Remove(remove) => write!(f, "{remove:?}"),
            Self::Room { node, room, .. } => write!(f, "node {} has {room:?}", node.0),
            Self::Limits { of, to, .. } => write!(f, "{of:?}: {to:?}"),
            Self::Hold {
                tenant, since_ms, ..
            } => write!(f, "hold on {tenant:?}: {since_ms:?}"),
            Self::Pipeline { tenant, on, .. } => write!(f, "pipeline of {tenant:?}: {on}"),
            Self::Confirm { tenant, of, .. } | Self::Received { tenant, of, .. } => {
                write!(f, "{} nodes confirmed for {tenant:?}", of.len())
            }
            Self::GiveUp { segment, .. } => write!(f, "{segment:?} is given up"),
        }
    }
}

/// What became of a [`Change`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// It is done.
    Done,
    /// It does not fit what is there, and nothing was changed.
    NotNow,
    /// Done, but not for these tenants.
    NotFor(Vec<OrgId>),
    /// These segments are not in the log any more.
    Removed(Vec<CompositionId>),
    /// What was confirmed holds for these nodes.
    Holds(Vec<NodeId>),
    /// To [`Change::Received`].
    Received {
        /// It holds for these nodes.
        nodes: Vec<NodeId>,
        /// It holds for the events.
        events: bool,
    },
}

/// What an auditor is told of one tenant at one node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Told {
    /// Where.
    pub node: NodeId,
    /// Everything that ended before this is in what follows, or lost.
    pub complete_to_ms: u64,
    /// The segments, the oldest first.
    pub segments: Vec<Stored>,
    /// Records of begun requests that no segment has yet.
    pub begun: Vec<Record>,
    /// What could not be kept.
    pub lost: Vec<Lost>,
    /// What may be lost, of any tenant.
    pub missing_ms: Vec<(u64, u64)>,
    /// What ended before this was there, and has been removed (`I-A8`).
    pub horizon_ms: u64,
    /// The receiver has what ended before this. Of a tenant without a pipeline it says nothing.
    pub confirmed_ms: u64,
    /// How often something came late from this node.
    pub late: u64,
    /// The receiver goes on without these.
    pub given_up: Vec<CompositionId>,
}

/// A file that the group does not take now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the audit log took another file of this node last")]
pub struct NotNext;

/// As much as the record takes in memory, about.
fn size(record: &Record) -> u64 {
    let identity = record.who.identity.as_ref().map_or(0, |i| i.len());
    RECORD_SIZE + (record.who.principal.len() + identity) as u64
}

/// A snapshot is JSON, where a key is a text.
mod listed {
    use super::{BTreeMap, Record, Uuid};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        records: &BTreeMap<(Uuid, u64), Record>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        to.collect_seq(records.iter().map(|((spool, _), record)| (spool, record)))
    }

    pub fn deserialize<'d, D: Deserializer<'d>>(
        from: D,
    ) -> Result<BTreeMap<(Uuid, u64), Record>, D::Error> {
        let records = Vec::<(Uuid, Record)>::deserialize(from)?.into_iter();
        Ok(records.map(|(s, r)| ((s, r.sequence), r)).collect())
    }
}

impl OfNode {
    fn lose(&mut self, lost: &[Lost]) {
        for lost in lost {
            let tenant = self.tenants.entry(lost.tenant.0).or_default();
            match tenant.lost.last_mut() {
                // Where a gap begins never changes: a receiver knows it by that.
                Some(l)
                    if l.from_ms <= lost.from_ms
                        && lost.from_ms <= l.to_ms.saturating_add(ONE_GAP_MS) =>
                {
                    l.to_ms = l.to_ms.max(lost.to_ms);
                    l.count = l.count.saturating_add(lost.count);
                }
                _ => tenant.lost.push(*lost),
            }
        }
    }
}

impl Ledger {
    /// Carry out a command.
    pub fn apply(&mut self, change: &Change) -> Answer {
        let done = match change {
            Change::HandOver(file) => self.hand_over(file).is_ok(),
            Change::Begun {
                node,
                spool,
                records,
            } => return Answer::NotFor(self.begun(*node, *spool, records)),
            Change::Merge { node, from, into } => self.merge(*node, from, into),
            Change::Gone(gone) => self.gone(gone),
            Change::Remove(remove) => {
                let removed = self.remove(remove);
                return removed.map_or(Answer::NotNow, Answer::Removed);
            }
            Change::Room { node, at_ms, room } => {
                self.set_room(*node, *at_ms, *room);
                true
            }
            Change::Limits { of, at_ms, to } => self.set_limits(*of, *at_ms, *to),
            Change::Hold {
                tenant,
                by,
                since_ms,
            } => {
                self.hold(*tenant, *by, *since_ms);
                true
            }
            Change::Pipeline { tenant, on, after } => self.set_pipeline(*tenant, *on, *after),
            Change::Confirm {
                tenant,
                generation,
                of,
                by,
            } => return Answer::Holds(self.confirm(*tenant, *generation, of, by)),
            Change::GiveUp {
                tenant,
                node,
                segment,
                generation,
            } => self.give_up(*tenant, *generation, *node, *segment),
            Change::Received { .. } => false,
            Change::Taken { file, at_ms } => {
                let taken = self.hand_over(file).is_ok();
                if taken {
                    self.heard(file.node, file.complete_to_ms, *at_ms);
                }
                taken
            }
        };
        if done {
            Answer::Done
        } else {
            Answer::NotNow
        }
    }

    /// Take a file, all of it or nothing.
    ///
    /// # Errors
    /// It does not follow the last one.
    pub fn hand_over(&mut self, file: &HandOver) -> Result<(), NotNext> {
        let node = self.nodes.entry(file.node.0).or_default();
        if node.last == Some(file.file) {
            // The answer to the first time was lost.
            return Ok(());
        }
        let id = file.file;
        let (start, spool) = (id.start, id.start.spool);
        if node.last != file.after || node.taken.get(&spool) >= Some(&id.place()) {
            return Err(NotNext);
        }
        let new_start = node.last.is_none_or(|last| last.start != start);
        node.gone = false;
        node.last = Some(id);
        node.taken.insert(spool, id.place());
        if file.complete_to_ms > node.complete_to_ms.saturating_add(WINDOW_MS) {
            node.steady_since_ms = file.complete_to_ms;
        }
        let before = node.complete_to_ms;
        node.complete_to_ms = before.max(file.complete_to_ms);
        node.ended = file.ended;
        node.damaged = file.damaged;
        node.missing_ms.extend(file.missing_ms);
        for stored in file.left.iter().chain(&file.segments) {
            let tenant = node.tenants.entry(stored.tenant.0).or_default();
            tenant.insert(*stored);
        }
        // For each tenant one at most.
        let has = file.segments.iter().map(|s| (s.tenant.0, s.sequences));
        let has: BTreeMap<Uuid, (u64, u64)> = has.collect();
        for (id, tenant) in &mut node.tenants {
            let has = has.get(id);
            if let Some((_, last)) = has {
                tenant.up_to = Some((spool, *last));
            }
            let mut freed = 0;
            tenant.begun.retain(|(of, sequence), r| {
                // The node was told of all of an earlier start, and `left` has them. One that
                // came since is of a request that did not go on: its node ended before.
                let there = (new_start && start.is_after(*of, *sequence))
                    || *of == spool && has.is_some_and(|(a, z)| (a..=z).contains(&sequence));
                freed += if there { size(r) } else { 0 };
                !there
            });
            node.begun = node.begun.saturating_sub(freed);
            if let Some(size) = self.begun.get_mut(id) {
                *size = size.saturating_sub(freed);
            }
        }
        self.begun.retain(|_, size| *size > 0);
        node.lose(&file.lost);
        let stored = file.left.iter().chain(&file.segments);
        let from = stored.map(|s| s.ended_ms.0);
        let from = from.chain(file.lost.iter().map(|l| l.from_ms));
        node.hear_of(from.chain(file.missing_ms.map(|m| m.0)).min(), before);
        Ok(())
    }

    /// What `node` left, which is not a part of the cluster any more. `None` if the group
    /// was told that it is gone, and has heard nothing of it since.
    #[must_use]
    pub fn remains(&self, node: NodeId) -> Option<Remains> {
        let Some(node) = self.nodes.get(&node.0) else {
            return Some(Remains::default());
        };
        let begun = node.tenants.values().flat_map(|t| &t.begun);
        let begun = begun.map(|((spool, _), record)| (*spool, record.clone()));
        (!node.gone).then(|| Remains {
            last: node.last,
            complete_to_ms: node.complete_to_ms,
            ended: node.ended,
            begun: begun.collect(),
        })
    }

    /// A node is gone for good, with what it had not handed over. `false`, and nothing is changed, if it has been heard of
    /// since somebody looked at its [`Self::remains`].
    ///
    /// If it comes back all the same, its files are taken: a record is better than the gap.
    pub fn gone(&mut self, gone: &Gone) -> bool {
        let there = self.remains(gone.node).unwrap_or_default();
        if self.nodes.get(&gone.node.0).is_some_and(|n| n.gone) {
            // The answer to the first time was lost.
            return there.begun.is_empty();
        }
        if there.last != gone.last || there.begun.len() as u64 != gone.begun {
            return false;
        }
        let node = self.nodes.entry(gone.node.0).or_default();
        node.gone = true;
        let before = node.complete_to_ms;
        node.complete_to_ms = before.max(gone.at_ms);
        node.missing_ms.extend(gone.missing_ms);
        for stored in &gone.left {
            let tenant = node.tenants.entry(stored.tenant.0).or_default();
            tenant.insert(*stored);
        }
        for (id, tenant) in &mut node.tenants {
            let begun = std::mem::take(&mut tenant.begun);
            let freed: u64 = begun.values().map(size).sum();
            if let Some(size) = self.begun.get_mut(id) {
                *size = size.saturating_sub(freed);
            }
        }
        node.begun = 0;
        self.begun.retain(|_, size| *size > 0);
        node.lose(&gone.lost);
        let from = gone.left.iter().map(|s| s.ended_ms.0);
        let from = from.chain(gone.lost.iter().map(|l| l.from_ms));
        node.hear_of(from.chain(gone.missing_ms.map(|m| m.0)).min(), before);
        true
    }

    /// The group has the record: a command was carried out twice, or so late that a segment
    /// has it and nobody waits for it. A spool's numbers of a tenant only go up.
    fn has(&self, node: NodeId, spool: Uuid, record: &Record) -> bool {
        let node = self.nodes.get(&node.0);
        let Some(tenant) = node.and_then(|n| n.tenants.get(&record.tenant.0)) else {
            return false;
        };
        let in_segment = |(s, last)| s == spool && record.sequence <= last;
        tenant.up_to.is_some_and(in_segment) || tenant.begun.contains_key(&(spool, record.sequence))
    }

    /// Requests of `node` that were begun. Gives the tenants whose records were not taken,
    /// none of them: they, or the node, have as much here as they may.
    pub fn begun(&mut self, node: NodeId, spool: Uuid, records: &[Record]) -> Vec<OrgId> {
        let mut of: BTreeMap<Uuid, BTreeMap<u64, &Record>> = BTreeMap::new();
        for record in records.iter().filter(|r| !self.has(node, spool, r)) {
            let of = of.entry(record.tenant.0).or_default();
            of.insert(record.sequence, record);
        }
        let mut refused = Vec::new();
        for (tenant, records) in of {
            let size: u64 = records.values().map(|r| size(r)).sum();
            let free = BEGUN_MAX.saturating_sub(self.begun.values().sum());
            let has = self.begun.get(&tenant).copied().unwrap_or(0);
            let of_node = self.nodes.get(&node.0).map_or(0, |n| n.begun);
            // As long as it has less than what is free: one tenant alone cannot take it all.
            // Nor can one node, which could name any tenant: it leaves a quarter.
            if has >= free || of_node >= free.saturating_mul(3) || size > free {
                refused.push(OrgId(tenant));
                continue;
            }
            self.begun.insert(tenant, has + size);
            let node = self.nodes.entry(node.0).or_default();
            node.gone = false;
            node.begun += size;
            let there = &mut node.tenants.entry(tenant).or_default().begun;
            there.extend(records.into_iter().map(|(n, r)| ((spool, n), r.clone())));
        }
        refused
    }

    /// `into` has the records of the segments `from`, and takes their place. `false`, and
    /// nothing is changed, if they are not there one after the other any more. `true` if it
    /// was done before: the node deletes what the list does not name.
    pub fn merge(&mut self, node: NodeId, from: &[CompositionId], into: &Stored) -> bool {
        let tenant = self.nodes.get_mut(&node.0);
        let Some(tenant) = tenant.and_then(|n| n.tenants.get_mut(&into.tenant.0)) else {
            return false;
        };
        let segments = &mut tenant.segments;
        if segments.iter().any(|s| s.object == into.object) {
            return true;
        }
        let Some(first) = from.first() else {
            return false;
        };
        let Some(at) = segments.iter().position(|s| s.object == *first) else {
            return false;
        };
        let there = segments[at..].iter().map(|s| s.object).take(from.len());
        if !there.eq(from.iter().copied()) {
            return false;
        }
        segments.splice(at..at + from.len(), [*into]);
        // Whoever merged them has read them.
        tenant
            .given_up
            .retain(|id| from.iter().all(|gone| gone.0 != *id));
        true
    }

    /// What `node` has to know to go on with a file of the start `of`.
    #[must_use]
    pub fn position(&self, node: NodeId, of: Start) -> Position {
        let Some(node) = self.nodes.get(&node.0) else {
            return Position::default();
        };
        let begun = node.tenants.values().flat_map(|t| &t.begun);
        let begun = begun.filter(|((spool, n), _)| of.is_after(*spool, *n));
        Position {
            last: node.last,
            taken: node.taken.get(&of.spool).copied(),
            complete_to_ms: node.complete_to_ms,
            ended: node.ended,
            damaged: node.damaged,
            begun: begun.map(|((s, _), r)| (*s, r.clone())).collect(),
        }
    }

    /// Everything about `tenant`, node by node.
    #[must_use]
    pub fn of(&self, tenant: OrgId) -> Vec<Told> {
        let nodes = self.nodes.iter();
        nodes
            .map(|(id, node)| {
                let there = node.tenants.get(&tenant.0).cloned().unwrap_or_default();
                // The time up to which all is known is put past the last record that came. Another
                // request may have ended in the same millisecond, and be lost.
                let missing = node.missing_ms.iter();
                let missing = missing.map(|(from, to)| (from.saturating_sub(1), *to));
                Told {
                    node: NodeId(*id),
                    complete_to_ms: node.complete_to_ms,
                    segments: there.segments,
                    begun: there.begun.into_values().collect(),
                    lost: there.lost,
                    missing_ms: missing.collect(),
                    horizon_ms: there.horizon_ms,
                    confirmed_ms: there.confirmed_ms,
                    late: node.late,
                    given_up: there.given_up.into_iter().map(CompositionId).collect(),
                }
            })
            .collect()
    }

    /// Like [`Self::of`]. One of the `members` that has not handed anything over yet is told of
    /// too: what was done there is not in the log.
    #[must_use]
    pub fn of_all(&self, tenant: OrgId, members: impl IntoIterator<Item = u64>) -> Vec<Told> {
        let mut told = self.of(tenant);
        let silent = members
            .into_iter()
            .filter(|id| !self.nodes.contains_key(id));
        told.extend(silent.map(|id| Told {
            node: NodeId(id),
            complete_to_ms: 0,
            segments: Vec::new(),
            begun: Vec::new(),
            lost: Vec::new(),
            missing_ms: Vec::new(),
            horizon_ms: 0,
            confirmed_ms: 0,
            late: 0,
            given_up: Vec::new(),
        }));
        told.sort_by_key(|t| t.node.0);
        told
    }

    /// Rows of segments that `node` wrote and can merge: one of a tenant, and not of too
    /// many tenants at once. Not those that begin with one of `without`.
    #[must_use]
    pub fn mergeable(&self, node: NodeId, without: &[CompositionId]) -> Vec<Vec<Stored>> {
        let without: BTreeSet<Uuid> = without.iter().map(|id| id.0).collect();
        let node = self.nodes.get(&node.0);
        let tenants = node.into_iter().flat_map(|n| n.tenants.values());
        let rows = tenants.flat_map(|t| super::merge::rows(&t.segments));
        let rows = rows.filter(|row| !without.contains(&row[0].object.0));
        rows.map(<[Stored]>::to_vec).take(ROWS_MAX).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests;
