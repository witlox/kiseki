//! Small segments become larger ones, so that the audit group's list of them stays short.
//!
//! The node that wrote them does it: sixteen that lie next to each other and are of one
//! level become one of the next. The group replaces them by it, or does nothing if one is
//! gone by then; only after that they are deleted.

use std::future::Future;

use kiseki_common::ids::{CompositionId, NodeId};

use super::record::Record;
use super::segment::{hash, Head, Segment};
use super::ship::{store, NotTaken, Objects, Stored};

/// So many become one.
const MANY: usize = 16;
/// Ten seconds, three minutes, forty, eleven hours. A larger one would have to stay as
/// long as its last record.
const LEVEL_MAX: u8 = 3;
/// They are in memory while they are merged.
const RECORDS_MAX: u64 = 1_000_000;

/// The audit group, for one who merges.
pub trait List: Send + Sync + 'static {
    /// Rows of segments that `node` wrote and can merge, not all at once, and none that
    /// begins with one of `without`.
    fn mergeable(
        &self,
        node: NodeId,
        without: Vec<CompositionId>,
    ) -> impl Future<Output = Result<Vec<Vec<Stored>>, NotTaken>> + Send;

    /// `into` takes the place of `from`. `false` if they are not there any more.
    fn merge(
        &self,
        node: NodeId,
        from: Vec<CompositionId>,
        into: Stored,
    ) -> impl Future<Output = Result<bool, NotTaken>> + Send;
}

/// The rows in `segments` that can become one each. They are one tenant's, the oldest first.
pub(super) fn rows(segments: &[Stored]) -> impl Iterator<Item = &[Stored]> {
    let mut rest = segments;
    std::iter::from_fn(move || loop {
        let row = rest.get(..MANY)?;
        if can_be_one(row) {
            rest = &rest[MANY..];
            return Some(row);
        }
        rest = &rest[1..];
    })
}

fn can_be_one(row: &[Stored]) -> bool {
    let level = row[0].level;
    // The numbers go back if the node lost its disk and its clock was behind, and where a
    // start began with what the one before had lost.
    let in_order = row.windows(2).all(|p| p[0].sequences.1 < p[1].sequences.0);
    level < LEVEL_MAX
        && row.iter().all(|s| s.level == level)
        && in_order
        && row.iter().map(|s| s.records).sum::<u64>() <= RECORDS_MAX
}

/// Merge what can be merged. Gives how many segments were made.
///
/// # Errors
/// The first error, after everything was done that can be: a segment that cannot be read
/// keeps nothing but its own row.
pub async fn round<L: List, O: Objects>(
    node: NodeId,
    list: &L,
    objects: &O,
) -> Result<usize, NotTaken> {
    let (mut made, mut first_error) = (0, None);
    // Rows that are left as they are, by their first segment. They would come again.
    let mut left = Vec::new();
    loop {
        let rows = list.mergeable(node, left.clone()).await?;
        if rows.is_empty() {
            return first_error.map_or(Ok(made), Err);
        }
        let mut stored = Vec::new();
        for from in rows {
            match merged(node, objects, &from).await {
                Ok(into) => stored.push((from, into)),
                Err(error) => {
                    left.push(from[0].object);
                    first_error = first_error.or(Some(error));
                }
            }
        }
        if !stored.is_empty() {
            // The sources go right after it.
            objects.settle().await?;
        }
        for (from, into) in stored {
            let first = from[0].object;
            match replace(node, list, objects, &from, into).await {
                Ok(true) => {
                    made += 1;
                    continue;
                }
                Ok(false) => {}
                Err(error) => first_error = first_error.or(Some(error)),
            }
            left.push(first);
        }
    }
}

/// `false` if some of `from` were removed meanwhile.
async fn replace<L: List, O: Objects>(
    node: NodeId,
    list: &L,
    objects: &O,
    from: &[Stored],
    into: Stored,
) -> Result<bool, NotTaken> {
    let from: Vec<_> = from.iter().map(|s| s.object).collect();
    let taken = list.merge(node, from.clone(), into).await?;
    // What nobody lists must not stay.
    let gone = if taken { from } else { vec![into.object] };
    let mut deleted = Ok(taken);
    for object in gone {
        if let Err(error) = objects.delete(object).await {
            deleted = deleted.and(Err(error));
        }
    }
    deleted
}

async fn merged<O: Objects>(
    node: NodeId,
    objects: &O,
    from: &[Stored],
) -> Result<Stored, NotTaken> {
    let head = Head {
        node,
        tenant: from[0].tenant,
    };
    let mut records: Vec<Record> = Vec::new();
    for stored in from {
        let bytes = objects.get(stored.object).await?;
        records.extend(checked(head, stored, bytes)?);
    }
    let level = from[0].level + 1;
    let work = move || store(head, &records, level);
    let made = tokio::task::spawn_blocking(work).await;
    let made = made.map_err(|e| NotTaken(e.to_string()))?;
    let (into, bytes) = made.map_err(|e| NotTaken(e.to_string()))?;
    objects.put(into.object, bytes).await?;
    Ok(into)
}

/// The records of a segment, if it is the one that the group knows.
///
/// # Errors
/// It is another, or damaged.
pub fn checked(head: Head, stored: &Stored, bytes: Vec<u8>) -> Result<Vec<Record>, NotTaken> {
    if hash(&bytes) != stored.hash {
        return Err(NotTaken(
            "a segment of audit records is not the one that was stored".into(),
        ));
    }
    let segment = Segment::decode(bytes.into()).map_err(|e| NotTaken(e.to_string()))?;
    if *segment.head() != head {
        return Err(NotTaken("a segment of another node or tenant".into()));
    }
    let records = segment.records(head.tenant);
    records.map_err(|e| NotTaken(e.to_string()))
}

#[cfg(test)]
mod tests;
