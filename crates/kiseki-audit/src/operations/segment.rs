//! A segment: what one tenant did at one node for some time, as it is stored.
//!
//! `magic | length of the head | head | records`. The head says which node
//! and whose. The records are stored by
//! column and compressed, and the tokens of leases come after the columns. There is one tenant in a segment and no more, so that what one
//! keeps, by a hold or a receiver that is away, keeps nothing of another's. The object
//! that a segment is stored as is encrypted like any other.
//!
//! The same records always give the same bytes: a node that crashed after it had stored
//! a segment, and before the audit group knew, stores it again as the same.

use std::hash::Hash;
use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId};
use serde::{Deserialize, Serialize};

use super::record::{take_tokens, tokens, Operation, Outcome, Record, Surface, Who};

/// Name and version of the format.
const MAGIC: &[u8; 8] = b"KSAUDOP1";
/// The head may not be larger. It takes less than 200 bytes.
const HEAD_MAX: usize = 4 << 10;
/// Nor may the records, before they are compressed.
const PLAIN_MAX: usize = 256 << 20;
const LEVEL: i32 = 3;

/// Why bytes are not a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a segment of audit records: {0}")]
pub struct NotASegment(pub(super) &'static str);

const UNWRITTEN: NotASegment = NotASegment("cannot be written");
const UNREAD: NotASegment = NotASegment("the records cannot be read");

/// Whose and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    /// The node that wrote it.
    pub node: NodeId,
    /// Whose records are in it.
    pub tenant: OrgId,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    head: Head,
    records: u64,
    /// The length of the records before they were compressed.
    plain: u64,
}

/// The records. Row `i` of each column is record `i`.
#[derive(Default, Serialize, Deserialize)]
struct Columns {
    /// Each less the one before it.
    sequence: Vec<u64>,
    /// Each less the one before it.
    at_ms: Vec<i64>,
    surface: Vec<Surface>,
    operation: Vec<Operation>,
    outcome: Vec<Outcome>,
    /// How many before this one the record is that it was begun with; 0 for none.
    begun: Vec<u64>,
    bytes: Vec<u64>,
    whos: Vec<Who>,
    who: Vec<u32>,
    namespaces: Vec<Option<NamespaceId>>,
    namespace: Vec<u32>,
    workflows: Vec<Option<uuid::Uuid>>,
    workflow: Vec<u32>,
    objects: Vec<Option<CompositionId>>,
    object: Vec<u32>,
}

/// Numbers for values, in the order in which they are first seen.
struct Numbered<T>(std::collections::HashMap<T, u32>, Vec<T>);

impl<T: Clone + Eq + Hash> Numbered<T> {
    fn new() -> Self {
        Self(std::collections::HashMap::new(), Vec::new())
    }

    fn of(&mut self, value: &T) -> Result<u32, NotASegment> {
        if let Some(n) = self.0.get(value) {
            return Ok(*n);
        }
        let n = u32::try_from(self.1.len()).map_err(|_| NotASegment("too many records"))?;
        self.0.insert(value.clone(), n);
        self.1.push(value.clone());
        Ok(n)
    }
}

impl Columns {
    fn of(records: &[Record]) -> Result<Self, NotASegment> {
        let mut to = Self::default();
        let (mut whos, mut namespaces) = (Numbered::new(), Numbered::new());
        let (mut workflows, mut objects) = (Numbered::new(), Numbered::new());
        let (mut sequence, mut at) = (0, 0);
        for r in records {
            let step = r.sequence.checked_sub(sequence);
            to.sequence.push(step.ok_or(NotASegment("out of order"))?);
            to.at_ms
                .push(i64::from_ne_bytes(r.at_ms.wrapping_sub(at).to_ne_bytes()));
            (sequence, at) = (r.sequence, r.at_ms);
            to.surface.push(r.surface);
            to.operation.push(r.operation);
            to.outcome.push(r.outcome);
            to.begun.push(match r.begun {
                None => 0,
                Some(n) if n < r.sequence => r.sequence - n,
                Some(_) => return Err(NotASegment("it ended before it was begun")),
            });
            to.bytes.push(r.bytes);
            to.who.push(whos.of(&r.who)?);
            to.namespace.push(namespaces.of(&r.namespace)?);
            to.workflow.push(workflows.of(&r.workflow)?);
            to.object.push(objects.of(&r.object)?);
        }
        (to.whos, to.namespaces) = (whos.1, namespaces.1);
        (to.workflows, to.objects) = (workflows.1, objects.1);
        Ok(to)
    }

    fn records(&self, tenant: OrgId, count: u64) -> Result<Vec<Record>, NotASegment> {
        const SHORT: NotASegment = NotASegment("a column is short");
        fn at<T: Clone>(values: &[T], numbers: &[u32], row: usize) -> Result<T, NotASegment> {
            let n = numbers.get(row).ok_or(SHORT)?;
            let value = usize::try_from(*n).ok().and_then(|n| values.get(n));
            value.cloned().ok_or(NotASegment("a value is missing"))
        }
        if u64::try_from(self.sequence.len()).ok() != Some(count) {
            return Err(NotASegment("not as many records as the head says"));
        }
        let mut records = Vec::with_capacity(self.sequence.len());
        let (mut sequence, mut at_ms) = (0_u64, 0_u64);
        for (row, step) in self.sequence.iter().enumerate() {
            sequence = sequence.wrapping_add(*step);
            at_ms = at_ms.wrapping_add_signed(*self.at_ms.get(row).ok_or(SHORT)?);
            records.push(Record {
                sequence,
                at_ms,
                surface: *self.surface.get(row).ok_or(SHORT)?,
                operation: *self.operation.get(row).ok_or(SHORT)?,
                outcome: *self.outcome.get(row).ok_or(SHORT)?,
                begun: match *self.begun.get(row).ok_or(SHORT)? {
                    0 => None,
                    n => Some(sequence.wrapping_sub(n)),
                },
                tenant,
                who: at(&self.whos, &self.who, row)?,
                namespace: at(&self.namespaces, &self.namespace, row)?,
                object: at(&self.objects, &self.object, row)?,
                workflow: at(&self.workflows, &self.workflow, row)?,
                bytes: *self.bytes.get(row).ok_or(SHORT)?,
                token: None,
            });
        }
        Ok(records)
    }
}

/// The hash by which the next segment and the audit group know this one.
#[must_use]
pub fn hash(bytes: &[u8]) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    let mut hash = [0; 32];
    hash.copy_from_slice(digest.as_ref());
    hash
}

/// `records` as they are stored. They are the head's tenant's, in the order of their
/// sequences.
///
/// # Errors
/// They are out of order, too many, or one is another tenant's.
pub fn encode(head: Head, records: &[Record]) -> Result<Vec<u8>, NotASegment> {
    if records.iter().any(|r| r.tenant != head.tenant) {
        return Err(NotASegment("a record of another tenant"));
    }
    let mut plain = postcard::to_allocvec(&Columns::of(records)?).map_err(|_| UNWRITTEN)?;
    plain.extend(tokens(records).map_err(|_| UNWRITTEN)?);
    if plain.len() > PLAIN_MAX {
        return Err(NotASegment("too many records"));
    }
    let packed =
        zstd::bulk::compress(&plain, LEVEL).map_err(|_| NotASegment("cannot be compressed"))?;
    let stored = postcard::to_allocvec(&Stored {
        head,
        records: records.len() as u64,
        plain: plain.len() as u64,
    })
    .map_err(|_| NotASegment("cannot be written"))?;
    let length = u32::try_from(stored.len()).map_err(|_| NotASegment("cannot be written"))?;
    let mut bytes = Vec::with_capacity(12 + stored.len() + packed.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&stored);
    bytes.extend_from_slice(&packed);
    Ok(bytes)
}

/// A segment as it was stored. The records are read when they are asked for.
pub struct Segment {
    stored: Stored,
    /// Where the records begin.
    from: usize,
    bytes: Arc<[u8]>,
}

impl Segment {
    /// Read the head.
    ///
    /// # Errors
    /// The bytes are not a segment.
    pub fn decode(bytes: Arc<[u8]>) -> Result<Self, NotASegment> {
        const SHORT: NotASegment = NotASegment("cut off");
        if bytes.get(..8).ok_or(SHORT)? != MAGIC {
            return Err(NotASegment("another format"));
        }
        let length = bytes.get(8..12).and_then(|b| b.try_into().ok());
        let length = u32::from_le_bytes(length.ok_or(SHORT)?) as usize;
        if length > HEAD_MAX {
            return Err(NotASegment("the head is too large"));
        }
        let from = 12 + length;
        let stored: Stored = postcard::from_bytes(bytes.get(12..from).ok_or(SHORT)?)
            .map_err(|_| NotASegment("the head cannot be read"))?;
        Ok(Self {
            stored,
            from,
            bytes,
        })
    }

    /// Which one it is.
    #[must_use]
    pub const fn head(&self) -> &Head {
        &self.stored.head
    }

    /// How many records are in it.
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.stored.records
    }

    /// The records of `tenant`, in the order of their sequences.
    ///
    /// # Errors
    /// It is another tenant's segment (`I-A2`), or the records cannot be read.
    pub fn records(&self, tenant: OrgId) -> Result<Vec<Record>, NotASegment> {
        if tenant != self.stored.head.tenant {
            return Err(NotASegment("it is another tenant's"));
        }
        let plain = usize::try_from(self.stored.plain).ok();
        let plain = plain.filter(|n| *n <= PLAIN_MAX);
        let plain = plain.ok_or(NotASegment("the records are too large"))?;
        let columns = zstd::bulk::decompress(&self.bytes[self.from..], plain)
            .map_err(|_| NotASegment("the records cannot be unpacked"))?;
        let (columns, rest) = postcard::take_from_bytes::<Columns>(&columns).map_err(|_| UNREAD)?;
        let mut records = columns.records(tenant, self.stored.records)?;
        take_tokens(&mut records, rest).ok_or(UNREAD)?;
        Ok(records)
    }
}

#[cfg(test)]
mod tests;
