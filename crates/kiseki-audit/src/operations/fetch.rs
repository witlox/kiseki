//! What the receiver of a tenant's pipeline reads (ADR-009 §7): everything that it has not confirmed
//! yet, node by node, and after each part up to where it has everything.
//!
//! It goes by one list of segments. If that is not true any more, because the node merged some of
//! them, the answer ends, and the next one goes on from what was confirmed.

use std::time::Duration;

use kiseki_common::ids::OrgId;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::ledger::{PipelineOf, Told, UpTo};
use super::read::{records, Lists, Part, AT_ONCE};
use super::ship::{NotTaken, Objects};

/// So many segments of a node are in an answer, or one with much to give keeps the others back.
const OF_A_NODE: usize = 8;
/// So many are in an answer altogether ...
const OF_ALL: usize = 64;
/// ... which takes no longer than this, one segment to read and one part to take: a reader has one
/// of few places.
const LASTS: Duration = Duration::from_secs(120);

/// Whoever has everything up to this part of the answer has everything that this says. The receiver
/// gives it back when its own copy is safe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fetched {
    /// Of which pipeline.
    pub generation: u64,
    /// Of which node, and up to when.
    pub up_to: UpTo,
}

/// Why there is no answer.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoAnswer {
    /// Nothing waits for a receiver.
    #[error("the tenant has no pipeline")]
    NoPipeline,
    /// The group does not say which segments there are.
    #[error(transparent)]
    NotNow(#[from] NotTaken),
}

/// Give what the receiver of `tenant` does not have. `is_more`: there is something that is not in this answer.
/// It ends early when nobody takes the answer any more.
///
/// # Errors
/// See [`NoAnswer`].
pub async fn fetch<L: Lists, O: Objects>(
    lists: &L,
    objects: &O,
    tenant: OrgId,
    now_ms: u64,
    is_more: bool,
    to: &mpsc::Sender<Part>,
) -> Result<(), NoAnswer> {
    // Before the list: if it is turned off and on in between, what this answer says does not count.
    let pipeline = lists.pipeline(tenant).await?;
    if !pipeline.on {
        return Err(NoAnswer::NoPipeline);
    }
    let mut all = lists.of(tenant).await?;
    all.sort_by_key(|told| told.confirmed_ms);
    let first = begin_with(all.len(), now_ms);
    all.rotate_left(first);
    let mut answer = Answer {
        lists,
        objects,
        tenant,
        pipeline,
        to,
        until: Instant::now() + LASTS,
        left: OF_ALL,
        is_more,
    };
    for told in all {
        if answer.is_over() {
            answer.is_more = true;
            break;
        }
        if answer.node(told).await?.is_none() {
            return Ok(());
        }
    }
    if answer.is_more {
        let _ = to.send(Part::More).await;
    }
    Ok(())
}

/// Which of so many nodes is first: every other time the one that waits longest, so that each has its turn,
/// and else any. Those with segments that take minutes and are not read in the end wait longest for good.
fn begin_with(nodes: usize, now_ms: u64) -> usize {
    let nodes = u64::try_from(nodes).unwrap_or(u64::MAX).max(1);
    let any = usize::try_from(now_ms / 2 % nodes).unwrap_or(0);
    if now_ms % 2 == 0 {
        0
    } else {
        any
    }
}

struct Answer<'a, L, O> {
    lists: &'a L,
    objects: &'a O,
    tenant: OrgId,
    pipeline: PipelineOf,
    to: &'a mpsc::Sender<Part>,
    until: Instant,
    /// So many segments may still be read.
    left: usize,
    /// There is something that is not in this answer.
    is_more: bool,
}

impl<L: Lists, O: Objects> Answer<'_, L, O> {
    fn is_over(&self) -> bool {
        self.left == 0 || Instant::now() >= self.until
    }

    /// `None`: nobody takes it.
    async fn give(&self, part: Part) -> Option<()> {
        self.to.send(part).await.ok()
    }

    /// What the receiver does not have of one node. `None`: nobody takes it.
    async fn node(&mut self, told: Told) -> Result<Option<()>, NotTaken> {
        let has = told.confirmed_ms;
        let lost = told.lost.iter().map(|l| (l.from_ms, l.to_ms, l.count));
        let head = Part::Node {
            node: told.node,
            complete_to_ms: told.complete_to_ms,
            lost: lost.filter(|(_, to, _)| *to > has).collect(),
            missing_ms: told.missing_ms.into_iter().filter(|m| m.1 > has).collect(),
            removed_before_ms: told.horizon_ms,
            confirmed_ms: Some(has),
        };
        if self.give(head).await.is_none() {
            return Ok(None);
        }
        let mut segments = told.segments;
        segments.retain(|s| s.ended_ms.1 >= has);
        // What is not sent yet begins with the next one, or later.
        segments.sort_by_key(|s| s.ended_ms);
        let mut fetched = Fetched {
            generation: self.pipeline.generation,
            up_to: UpTo {
                node: told.node,
                to_ms: has,
                late: told.late,
            },
        };
        for (at, stored) in segments.iter().enumerate() {
            if at == OF_A_NODE || self.is_over() {
                self.is_more = true;
                return Ok(Some(()));
            }
            self.left -= 1;
            let next = segments.get(at + 1).map_or(u64::MAX, |s| s.ended_ms.0);
            let next = next.min(told.complete_to_ms);
            let unreadable = |why, given_up| Part::Unreadable {
                ended_ms: stored.ended_ms,
                records: stored.records,
                why,
                segment: stored.object,
                given_up,
            };
            let mut some = match records(self.objects, *stored).await {
                Ok(some) => some,
                Err(why) => {
                    let now = self.lists.of(self.tenant).await?;
                    let mut now = now.iter().filter(|t| t.node == told.node);
                    if !now.any(|t| t.segments.iter().any(|s| s.object == stored.object)) {
                        self.is_more = true;
                        return Ok(Some(()));
                    }
                    if told.given_up.contains(&stored.object) {
                        // Whoever has the records after it has this in its place.
                        if self.give(unreadable(why, true)).await.is_none()
                            || self.up_to(&mut fetched, next).await.is_none()
                        {
                            return Ok(None);
                        }
                        continue;
                    }
                    // Nothing is confirmed past it. If it stays like this, the tenant's admin gives
                    // it up, and nobody does that for them.
                    return Ok(self.give(unreadable(why, false)).await);
                }
            };
            some.retain(|r| r.at_ms >= has);
            loop {
                let rest = some.split_off(some.len().min(AT_ONCE));
                let then = rest.first().map_or(next, |r| r.at_ms.min(next));
                if !some.is_empty() && self.give(Part::Records(some)).await.is_none() {
                    return Ok(None);
                }
                if self.up_to(&mut fetched, then).await.is_none() {
                    return Ok(None);
                }
                some = rest;
                if some.is_empty() {
                    break;
                }
                if Instant::now() >= self.until {
                    self.is_more = true;
                    return Ok(Some(()));
                }
            }
        }
        // Also if there was no segment: gaps can be confirmed, and time without records.
        Ok(self.up_to(&mut fetched, told.complete_to_ms).await)
    }

    /// Everything that ended before `to_ms` is sent. It is said if it is news.
    async fn up_to(&self, fetched: &mut Fetched, to_ms: u64) -> Option<()> {
        if to_ms <= fetched.up_to.to_ms {
            return Some(());
        }
        fetched.up_to.to_ms = to_ms;
        self.give(Part::Fetched(*fetched)).await
    }
}

#[cfg(test)]
mod tests;
