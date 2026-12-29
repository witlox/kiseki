//! What the receiver of a tenant's pipeline gets: first the events of the tenant's own stream that it has not
//! confirmed (ADR-009 §8), if it takes them, and then the records of operations.

use std::future::Future;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::fetch::{fetch, NoAnswer};
use super::read::{Lists, Part};
use super::ship::{NotTaken, Objects};
use crate::raft::{EventsTold, EVENTS_AT_ONCE};

/// So many are in an answer altogether ...
const OF_ALL: usize = 10_000;
/// ... and they take no longer than this, and one part to take. The nodes have a time of their own.
const LASTS: Duration = Duration::from_secs(30);

/// Who has the events.
pub trait Streams: Send + Sync + 'static {
    /// Those of the stream of `tenant` after number `after`, or after the last that is confirmed.
    fn events(
        &self,
        tenant: OrgId,
        after: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<EventsTold, NotTaken>> + Send;
}

/// Give all that the receiver of `tenant` does not have. It ends early when nobody takes the answer any more.
///
/// # Errors
/// See [`NoAnswer`].
pub async fn answer<L: Lists + Streams, O: Objects>(
    lists: &L,
    objects: &O,
    tenant: OrgId,
    with_events: bool,
    now_ms: u64,
    to: &mpsc::Sender<Part>,
) -> Result<(), NoAnswer> {
    let is_more = with_events && events(lists, tenant, to).await?;
    fetch(lists, objects, tenant, now_ms, is_more, to).await
}

/// Give what the receiver of `tenant` does not have of them. Gives whether there is more. It ends early when nobody
/// takes the answer any more.
///
/// # Errors
/// See [`NoAnswer`].
async fn events<L: Lists + Streams>(
    lists: &L,
    tenant: OrgId,
    to: &mpsc::Sender<Part>,
) -> Result<bool, NoAnswer> {
    // Before the events, for the reason that `fetch` has.
    let pipeline = lists.pipeline(tenant).await?;
    if !pipeline.on {
        return Err(NoAnswer::NoPipeline);
    }
    let until = Instant::now() + LASTS;
    let mut left = OF_ALL;
    let mut after = None;
    loop {
        let told = lists
            .events(tenant, after, left.min(EVENTS_AT_ONCE))
            .await?;
        let mut parts = Vec::new();
        if after.is_none() {
            parts.push(Part::Events {
                confirmed: told.confirmed,
                first: told.first,
                removed_before_ms: told.removed_before_ms,
            });
        }
        left = left.saturating_sub(told.events.len());
        let last = told.events.last().map(|event| event.sequence);
        if let Some(last) = last {
            parts.push(Part::Told(told.events));
            parts.push(Part::ToldTo {
                generation: pipeline.generation,
                last,
            });
        }
        for part in parts {
            if to.send(part).await.is_err() {
                return Ok(false);
            }
        }
        match last {
            Some(last) if last < told.last => after = Some(last),
            _ => return Ok(false),
        }
        if left == 0 || Instant::now() >= until {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests;
