//! What an auditor reads: the records of one tenant for some time, node by node, and what is
//! missing of them.
//!
//! Nothing is left out without a word: a gap, a crash, and a segment that cannot be read are
//! told in their place, and for each node up to when its records are complete.

use std::future::Future;

use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use tokio::sync::mpsc;

use super::fetch::Fetched;
use super::ledger::{PipelineOf, Told};
use super::record::Record;
use super::segment::{hash, NotASegment, Segment};
use super::ship::{NotTaken, Objects, Stored};
use crate::raft::EventTold;

/// So many records are given at a time.
pub(super) const AT_ONCE: usize = 1000;

/// Whose records, and of when.
#[derive(Clone, Copy, Debug)]
pub struct Question {
    /// Whose.
    pub tenant: OrgId,
    /// Those that ended at this time, in milliseconds since 1970, or later.
    pub from_ms: u64,
    /// Those that ended before this one.
    pub to_ms: u64,
}

impl Question {
    fn is_about(&self, (from, to): (u64, u64)) -> bool {
        from < self.to_ms && self.from_ms < to
    }
}

/// One part of the answer. Those of a node come one after the other, and
/// [`Part::Node`] is the first of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// What follows is of this node.
    Node {
        /// Which.
        node: NodeId,
        /// Everything that ended before this is in the answer, or told to be missing.
        complete_to_ms: u64,
        /// Records that there was no room for: when they ended (from, before), and how many.
        lost: Vec<(u64, u64, u64)>,
        /// The node crashed: it is not known how many records that ended then are missing.
        missing_ms: Vec<(u64, u64)>,
        /// Those that ended before this were there and have been removed, as the audit log's
        /// limits say (`I-A8`). 0: none.
        removed_before_ms: u64,
        /// For the receiver of a pipeline: it has what ended before this, and the answer is the rest.
        confirmed_ms: Option<u64>,
    },
    /// Records, in the order in which the requests ended.
    Records(Vec<Record>),
    /// Records that are there and cannot be read now.
    Unreadable {
        /// The first and the last of them ended then.
        ended_ms: (u64, u64),
        /// How many of them there are.
        records: u64,
        /// Why.
        why: String,
        /// Which segment has them.
        segment: CompositionId,
        /// The tenant's admin has the receiver go on without it.
        given_up: bool,
    },
    /// For the receiver of a pipeline.
    Fetched(Fetched),
    /// For the receiver of a pipeline, before the events of the tenant's own stream.
    Events {
        /// It had those up to this number.
        confirmed: u64,
        /// The first that is still there, or the next one if there is none.
        first: u64,
        /// Before what time events may have left. 0: none has.
        removed_before_ms: u64,
    },
    /// Events, in the order of their numbers.
    Told(Vec<EventTold>),
    /// Whoever has everything up to this part has all events up to this number.
    ToldTo {
        /// Of which pipeline.
        generation: u64,
        /// The number.
        last: u64,
    },
    /// The last part of an answer for the receiver of a pipeline, if there is more than it has.
    More,
}

/// Who knows which segments there are.
pub trait Lists: Send + Sync + 'static {
    /// Everything about `tenant`, node by node, as it is now.
    fn of(&self, tenant: OrgId) -> impl Future<Output = Result<Vec<Told>, NotTaken>> + Send;
    /// What is known of its pipeline.
    fn pipeline(&self, tenant: OrgId) -> impl Future<Output = Result<PipelineOf, NotTaken>> + Send;
}

/// Whether the records of `part` are among those of `whole`, which was merged of it.
fn is_in(part: &Stored, whole: &Stored) -> bool {
    let in_range = |a: (u64, u64), b: (u64, u64)| b.0 <= a.0 && a.1 <= b.1;
    in_range(part.sequences, whole.sequences) && in_range(part.ended_ms, whole.ended_ms)
}

/// The records of `stored`, which has to be what the group says.
pub(super) async fn records<O: Objects>(
    objects: &O,
    stored: Stored,
) -> Result<Vec<Record>, String> {
    let bytes = objects.get(stored.object).await;
    let bytes = bytes.map_err(|e| e.to_string())?;
    let opened = tokio::task::spawn_blocking(move || {
        if hash(&bytes) != stored.hash {
            return Err(NotASegment("it is not the one that was stored"));
        }
        Segment::decode(bytes.into())?.records(stored.tenant)
    });
    let opened = opened.await.map_err(|e| e.to_string())?;
    opened.map_err(|e| e.to_string())
}

/// Answer `question`. It ends early when nobody takes the answer any more.
///
/// # Errors
/// The group does not say which segments there are.
pub async fn read<L: Lists, O: Objects>(
    lists: &L,
    objects: &O,
    question: Question,
    to: &mpsc::Sender<Part>,
) -> Result<(), NotTaken> {
    for told in lists.of(question.tenant).await? {
        let node = told.node;
        let lost = told.lost.iter().map(|l| (l.from_ms, l.to_ms, l.count));
        let lost = lost.filter(|(from, to, _)| question.is_about((*from, *to)));
        let missing = told.missing_ms.iter().copied();
        let missing = missing.filter(|during| question.is_about(*during));
        let head = Part::Node {
            node,
            complete_to_ms: told.complete_to_ms,
            lost: lost.collect(),
            missing_ms: missing.collect(),
            removed_before_ms: told.horizon_ms,
            confirmed_ms: None,
        };
        if to.send(head).await.is_err() {
            return Ok(());
        }
        let mut segments = told.segments;
        let mut at = 0;
        // Those before it were given already.
        let mut from = 0;
        while let Some(stored) = segments.get(at).copied() {
            let (begins, ends) = stored.ended_ms;
            if !question.is_about((begins, ends.saturating_add(1))) {
                at += 1;
                continue;
            }
            let some = match records(objects, stored).await {
                Ok(some) => some,
                Err(why) => {
                    // It may have been merged into another one since the list was made.
                    let now = lists.of(question.tenant).await?;
                    let now = now.into_iter().find(|t| t.node == node);
                    let removed = now
                        .as_ref()
                        .is_some_and(|t| t.horizon_ms > stored.ended_ms.1);
                    let now = now.map_or_else(Vec::new, |t| t.segments);
                    let merged = now.iter().position(|s| is_in(&stored, s));
                    match merged {
                        Some(i) if now[i].object != stored.object => {
                            (segments, at, from) = (now, i, from.max(stored.sequences.0));
                            continue;
                        }
                        _ => {
                            let why = if removed {
                                "they were removed a moment ago: their time was over, or there was no room".to_owned()
                            } else {
                                why
                            };
                            let unreadable = Part::Unreadable {
                                ended_ms: stored.ended_ms,
                                records: stored.records,
                                why,
                                segment: stored.object,
                                given_up: false,
                            };
                            if to.send(unreadable).await.is_err() {
                                return Ok(());
                            }
                            (at, from) = (at + 1, 0);
                            continue;
                        }
                    }
                }
            };
            let wanted = some.into_iter().filter(|r| r.sequence >= from);
            if !give(&question, wanted, to).await {
                return Ok(());
            }
            (at, from) = (at + 1, 0);
        }
        if !give(&question, told.begun.into_iter(), to).await {
            return Ok(());
        }
    }
    Ok(())
}

/// `false`: nobody takes them.
async fn give(
    question: &Question,
    records: impl Iterator<Item = Record> + Send,
    to: &mpsc::Sender<Part>,
) -> bool {
    let of_then = |r: &Record| (question.from_ms..question.to_ms).contains(&r.at_ms);
    let mut records = records.filter(of_then).peekable();
    while records.peek().is_some() {
        let some = records.by_ref().take(AT_ONCE).collect();
        if to.send(Part::Records(some)).await.is_err() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests;
