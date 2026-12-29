//! From the spool into the audit log: each file of the spool becomes a segment for each
//! tenant in it, and the audit group is told of all of them in one command.
//!
//! The group has taken a file or it has not, and the node can always tell which: the group
//! keeps for each spool how far it took its files, and takes none twice, also if a removal
//! did not outlive a loss of power. A file that is not exactly the next one leaves a gap: it
//! is counted, and no clock has a say in it.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::record::Record;
use super::recorder::{first_sequence, Lost};
use super::segment::{encode, hash, Head, NotASegment};
use super::spool::{Closed, Contents};

/// Between two attempts, at first and at most.
const AGAIN: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(20));
/// After so many errors of the disk a file is given up. Others wait behind it.
const READS: u32 = 5;
/// Errors of the disk that are about the file that is read. Any other one, such as too many
/// open files, passes, or somebody has to do something about it: the file waits.
const OF_THE_FILE: [i32; 6] = [
    libc::EIO,
    libc::EISDIR,
    libc::EBADMSG,
    libc::EUCLEAN,
    libc::ENODATA,
    libc::EREMOTEIO,
];

/// One start of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// The spool on its disk. A disk that was replaced has another one.
    pub spool: Uuid,
    /// The incarnation of the start before it with this spool. A count would say the same
    /// again after the directory was put back from a copy.
    pub before: Option<u64>,
    /// By the clock, and more than that of the last start. Numbers of records begin with it.
    pub incarnation: u64,
}

impl Start {
    /// Whether a record with this number, of the spool `spool`, is of an earlier start.
    pub(super) fn is_after(&self, spool: Uuid, sequence: u64) -> bool {
        self.spool != spool || sequence < first_sequence(self.incarnation)
    }
}

/// A file of a node's spool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileId {
    /// Which start of the node wrote it.
    pub start: Start,
    /// Its number, from 1.
    pub number: u64,
}

impl FileId {
    /// Its place among the files of its spool: the start, by its incarnation, and the number.
    #[must_use]
    pub const fn place(&self) -> (u64, u64) {
        (self.start.incarnation, self.number)
    }

    /// Whether nothing can be missing between what the group has and this one.
    fn follows(&self, position: &Position) -> bool {
        let Some(last) = position.last else {
            return self.start.before.is_none() && self.number == 1;
        };
        if last.start == self.start {
            return self.number == last.number + 1 && !position.damaged;
        }
        let next_start = last.start.spool == self.start.spool
            && self.start.before == Some(last.start.incarnation);
        next_start && self.number == 1 && position.ended
    }
}

/// What the audit group knows of a node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// The file that it took last.
    pub last: Option<FileId>,
    /// The place of the last one that it took of the spool that was asked about.
    pub taken: Option<(u64, u64)>,
    /// Everything that ended before this at the node is in the audit log, or a gap there.
    pub complete_to_ms: u64,
    /// The node was stopped in order after that.
    pub ended: bool,
    /// The end of that file could not be read.
    pub damaged: bool,
    /// Requests that were begun before the start that was asked about, and that no segment
    /// has, each with its spool: what the node had on its disk of them is lost.
    pub begun: Vec<(Uuid, Record)>,
}

/// A segment that was stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// Whose records are in it.
    pub tenant: OrgId,
    /// Where it is.
    pub object: CompositionId,
    /// SHA-256 of its content.
    pub hash: [u8; 32],
    /// The first and the last of its records ended then.
    pub ended_ms: (u64, u64),
    /// Their sequences. The tenant has no record in between that is not in here.
    pub sequences: (u64, u64),
    /// How often it was merged of smaller ones.
    pub level: u8,
    /// How many records.
    pub records: u64,
    /// Its size.
    pub bytes: u64,
}

/// One file of a node's spool, for the audit group: it takes all of it or nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandOver {
    /// Whose spool.
    pub node: NodeId,
    /// The group takes it only if this is what it took last of the node.
    pub after: Option<FileId>,
    /// The file.
    pub file: FileId,
    /// See [`Position::complete_to_ms`].
    pub complete_to_ms: u64,
    /// See [`Position::ended`].
    pub ended: bool,
    /// See [`Position::damaged`].
    pub damaged: bool,
    /// A segment for each tenant that has records in the file.
    pub segments: Vec<Stored>,
    /// Segments with [`Position::begun`], in the first file of a start: they are older, and
    /// their numbers may be of another spool.
    pub left: Vec<Stored>,
    /// What could not be kept, of one tenant each.
    pub lost: Vec<Lost>,
    /// The node may have lost records of any tenant that ended in this time: it crashed, or
    /// a file was not readable. The clock may have been wrong then.
    pub missing_ms: Option<(u64, u64)>,
}

/// It did not work, or nobody knows. It is tried again.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NotTaken(pub String);

/// The audit group, as the node sees it.
pub trait Group: Send + Sync + 'static {
    /// Requests that were begun: they wait until the group has these records. Gives the
    /// tenants whose records it did not take, because they have too many there.
    fn begun(
        &self,
        node: NodeId,
        spool: Uuid,
        records: Vec<Record>,
    ) -> impl Future<Output = Result<Vec<OrgId>, NotTaken>> + Send;

    /// What it knows of `node`, everything included that it was told before this call, for
    /// a file of the start `of`.
    fn position(
        &self,
        node: NodeId,
        of: Start,
    ) -> impl Future<Output = Result<Position, NotTaken>> + Send;

    /// Take a file.
    fn hand_over(&self, file: HandOver) -> impl Future<Output = Result<(), NotTaken>> + Send;
}

/// Where segments are stored, as durable as any object.
pub trait Objects: Send + Sync + 'static {
    /// Store it. The same one may be stored again.
    fn put(
        &self,
        id: CompositionId,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<(), NotTaken>> + Send;

    /// Returns when a loss of power anywhere takes nothing away of what was put before.
    fn settle(&self) -> impl Future<Output = Result<(), NotTaken>> + Send;

    /// Read it.
    fn get(&self, id: CompositionId) -> impl Future<Output = Result<Vec<u8>, NotTaken>> + Send;

    /// Delete it. That it is not there any more is no error.
    fn delete(&self, id: CompositionId) -> impl Future<Output = Result<(), NotTaken>> + Send;
}

/// Takes the spool's files into the audit log, one after the other.
#[derive(Debug)]
pub struct Shipper<G, O> {
    node: NodeId,
    group: G,
    objects: O,
    now_ms: fn() -> u64,
    /// `None` if it has to be asked for: at the start, and after an error.
    position: Option<Position>,
    /// So often the disk could not read the file that is next.
    unread: u32,
}

impl<G: Group, O: Objects> Shipper<G, O> {
    /// For the spool of `node`.
    pub const fn new(node: NodeId, group: G, objects: O, now_ms: fn() -> u64) -> Self {
        Self {
            node,
            group,
            objects,
            now_ms,
            position: None,
            unread: 0,
        }
    }

    /// Returns when the audit log has the records of `file`, and the file is gone: `true`. Or
    /// when it was set aside: `false`.
    pub async fn ship(&mut self, file: &Closed) -> bool {
        let mut wait = AGAIN.0;
        loop {
            let error = match self.attempt(file).await {
                Ok(taken) => return taken,
                Err(error) => error,
            };
            tracing::warn!(
                file = ?file.id.place(),
                %error,
                "records of operations stay on this node: the audit log did not take them"
            );
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(AGAIN.1);
        }
    }

    async fn attempt(&mut self, file: &Closed) -> Result<bool, NotTaken> {
        let id = file.id;
        let known = self.position.take();
        // At the first file of a start the group is asked what the one before lost.
        let same_start = |p: &Position| p.last.is_some_and(|l| l.start == id.start);
        let position = if let Some(position) = known.filter(same_start) {
            position
        } else {
            self.group.position(self.node, id.start).await?
        };
        let this = file.clone();
        match position.taken {
            // By an earlier attempt, or before a crash that brought it back.
            Some(taken) if taken.0 == id.start.incarnation && taken >= id.place() => {
                self.position = Some(position);
            }
            // The group has files of a later start. This one was taken before those, or the
            // directory was put back from a copy: nobody can say which, so it is kept.
            Some(taken) if taken > id.place() => {
                tracing::error!(
                    file = ?id.place(),
                    "a file of the audit spool is older than what the audit log has of this \
                     node: it is set aside, and what is only in it is in no segment"
                );
                off_thread(move || this.set_aside()).await?;
                self.position = Some(position);
                return Ok(false);
            }
            _ => match on_disk(move || this.read()).await? {
                Ok(contents) => self.position = self.hand_over(position, id, contents).await?,
                Err(error) => {
                    let gone = error.kind() == std::io::ErrorKind::NotFound && file.has_place();
                    let of_the_file = error.raw_os_error();
                    if gone || of_the_file.is_some_and(|e| OF_THE_FILE.contains(&e)) {
                        self.unread += 1;
                    }
                    if self.unread < READS {
                        return Err(of_the_disk(&error));
                    }
                    tracing::error!(
                        file = ?id.place(),
                        %error,
                        "a file of the audit spool cannot be read: what was in it is a gap"
                    );
                    let aside = file.clone();
                    off_thread(move || aside.set_aside()).await?;
                    self.unread = 0;
                    self.position = Some(position);
                    return Ok(false);
                }
            },
        }
        self.unread = 0;
        let gone = file.clone();
        off_thread(move || gone.remove()).await?;
        Ok(true)
    }

    /// Gives what the group knows then, if that is certain.
    async fn hand_over(
        &self,
        position: Position,
        id: FileId,
        contents: Contents,
    ) -> Result<Option<Position>, NotTaken> {
        if contents.damaged {
            tracing::error!(
                file = ?id.place(),
                "a file of the audit spool ends in something unreadable: what was there is a gap"
            );
        }
        let Some(plan) = plan(self.node, id, contents, &position, (self.now_ms)()) else {
            // It was made just before a crash. The next one does not follow the last.
            return Ok(Some(position));
        };
        for (stored, bytes) in plan.bytes {
            self.objects.put(stored, bytes).await?;
        }
        if !(plan.told.segments.is_empty() && plan.told.left.is_empty()) {
            self.objects.settle().await?;
        }
        let position = Position {
            last: Some(id),
            taken: Some(id.place()),
            complete_to_ms: plan.told.complete_to_ms,
            ended: plan.told.ended,
            damaged: plan.told.damaged,
            begun: Vec::new(),
        };
        self.group.hand_over(plan.told).await?;
        Ok(Some(position))
    }
}

/// On a thread that may block. The outer error is not the disk's.
async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<std::io::Result<T>, NotTaken> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|e| NotTaken(e.to_string()))
}

fn of_the_disk(error: &std::io::Error) -> NotTaken {
    NotTaken(format!("the spool's disk: {error}"))
}

async fn off_thread(
    work: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> Result<(), NotTaken> {
    on_disk(work).await?.map_err(|e| of_the_disk(&e))
}

struct Plan {
    told: HandOver,
    bytes: Vec<(CompositionId, Vec<u8>)>,
}

/// What becomes of a file. `None` if it does not say anything.
fn plan(
    node: NodeId,
    file: FileId,
    contents: Contents,
    position: &Position,
    now_ms: u64,
) -> Option<Plan> {
    let (from, to) = contents.covers?;
    // The clock may have been wrong when they ended. Times go on from what the group has,
    // and are never ahead: a record from the future could not be removed for as long (`I-A8`).
    let floor = position.complete_to_ms;
    let now_ms = now_ms.max(floor);
    let in_order = |at: u64| at.clamp(floor, now_ms);
    let from = in_order(from);
    let complete_to_ms = in_order(to).max(from);
    let missing = !file.follows(position);

    // The numbers of another spool are not in one order with those of this one.
    // Only with the first file of a start, which is when the group lets go of them: one of
    // which it hears later is for the next start.
    let first_of_start = position.last.is_none_or(|last| last.start != file.start);
    let begun = position.begun.iter().filter(|_| first_of_start);
    let mut of: BTreeMap<Uuid, Vec<Record>> = BTreeMap::new();
    for record in contents.records {
        of.entry(record.tenant.0).or_default().push(record);
    }
    let mut packing = Packing::new(node, (floor, now_ms));
    packing.gaps = contents.lost;
    for l in &mut packing.gaps {
        l.from_ms = in_order(l.from_ms);
        l.to_ms = in_order(l.to_ms).max(l.from_ms + 1);
    }
    let left = packing.begun(begun);
    let segments = of.into_iter();
    let segments = segments.filter_map(|(tenant, records)| packing.segment(tenant, records));
    let segments = segments.collect();
    // What comes after this file is later than all that is in it, whatever the clock says.
    let complete_to_ms = complete_to_ms.max(packing.after_ms());
    let told = HandOver {
        node,
        after: position.last,
        file,
        complete_to_ms,
        ended: contents.ended,
        damaged: contents.damaged,
        segments,
        left,
        lost: packing.gaps,
        missing_ms: missing.then_some((floor, from.max(floor + 1))),
    };
    Some(Plan {
        told,
        bytes: packing.bytes,
    })
}

/// Makes segments of records whose times all are in `range`.
struct Packing {
    node: NodeId,
    range: (u64, u64),
    /// Of each tenant.
    latest: BTreeMap<Uuid, u64>,
    bytes: Vec<(CompositionId, Vec<u8>)>,
    gaps: Vec<Lost>,
}

impl Packing {
    /// All records ended before this, and it is a time in which none ended: otherwise two
    /// segments could not be told apart by their time, and none could leave without the other.
    fn after_ms(&self) -> u64 {
        let latest = self.latest.values().copied().max();
        latest.map_or(0, |latest| latest + 1)
    }

    const fn new(node: NodeId, range: (u64, u64)) -> Self {
        Self {
            node,
            range,
            latest: BTreeMap::new(),
            bytes: Vec::new(),
            gaps: Vec::new(),
        }
    }

    /// One of a tenant and a spool: the numbers of two are not in one order.
    fn begun<'a>(&mut self, begun: impl Iterator<Item = &'a (Uuid, Record)>) -> Vec<Stored> {
        let mut of: BTreeMap<(Uuid, Uuid), Vec<Record>> = BTreeMap::new();
        for (spool, record) in begun {
            let of = of.entry((record.tenant.0, *spool)).or_default();
            of.push(record.clone());
        }
        let of = of.into_iter();
        let stored = of.filter_map(|((tenant, _), records)| self.segment(tenant, records));
        stored.collect()
    }

    /// `None` if they cannot be stored, which is a gap then.
    fn segment(&mut self, tenant: Uuid, mut records: Vec<Record>) -> Option<Stored> {
        let (floor, now_ms) = self.range;
        let latest = self.latest.entry(tenant);
        let latest = latest.and_modify(|latest| *latest += 1).or_insert(floor);
        for record in &mut records {
            *latest = record.at_ms.clamp(floor, now_ms).max(*latest);
            record.at_ms = *latest;
        }
        let (node, tenant) = (self.node, OrgId(tenant));
        match store(Head { node, tenant }, &records, 0) {
            Ok((stored, content)) => {
                self.bytes.push((stored.object, content));
                Some(stored)
            }
            Err(error) => {
                // Trying again would give the same, and keep all that comes after it.
                let count = records.len() as u64;
                tracing::error!(%error, count, "records of operations cannot be stored: a gap");
                self.gaps.push(Lost {
                    tenant,
                    from_ms: records.first().map_or(floor, |r| r.at_ms),
                    to_ms: *latest + 1,
                    count,
                });
                None
            }
        }
    }
}

/// What the group has of a node that is not a part of the cluster any more, and that no
/// file of the node will ever finish.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remains {
    /// The last file that it handed over.
    pub last: Option<FileId>,
    /// Up to there the group knows of everything.
    pub complete_to_ms: u64,
    /// It stopped in order then.
    pub ended: bool,
    /// Records of requests that it began, each with its spool.
    pub begun: Vec<(Uuid, Record)>,
}

/// The end of a node's records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gone {
    /// Whose.
    pub node: NodeId,
    /// [`Remains::last`], as it was when this was made.
    pub last: Option<FileId>,
    /// So many [`Remains::begun`] there were.
    pub begun: u64,
    /// Nothing comes from the node after this.
    pub at_ms: u64,
    /// What ended then and was not handed over is lost.
    pub missing_ms: Option<(u64, u64)>,
    /// The segments that have the begun records.
    pub left: Vec<Stored>,
    /// Those that could not be stored.
    pub lost: Vec<Lost>,
}

/// A node may be seen to be taken out so long after it was, and its clock may be behind by
/// [`super::AHEAD_MS`].
const SEEN_LATE_MS: u64 = 10_000 + super::AHEAD_MS;

/// What the group has to be told of a node that is gone, and the objects that have to be
/// stored before that. `out_ms` is when it was seen that the node was taken out. If it stopped in order
/// then or later, nothing is missing. If it did before that, it may have been started again,
/// and nobody has heard of it.
#[must_use]
pub fn close(
    node: NodeId,
    remains: &Remains,
    out_ms: u64,
    now_ms: u64,
) -> (Gone, Vec<(CompositionId, Vec<u8>)>) {
    let floor = remains.complete_to_ms;
    let ended = remains.ended && floor.saturating_add(SEEN_LATE_MS) >= out_ms;
    let at_ms = now_ms.max(floor);
    let mut packing = Packing::new(node, (floor, at_ms));
    let left = packing.begun(remains.begun.iter());
    let at_ms = at_ms.max(packing.after_ms());
    let gone = Gone {
        node,
        last: remains.last,
        begun: remains.begun.len() as u64,
        at_ms,
        missing_ms: (!ended).then_some((floor, at_ms.max(floor + 1))),
        left,
        lost: packing.gaps,
    };
    (gone, packing.bytes)
}

/// `records` as a segment. The object is named by its content: another attempt may make
/// another segment, and must not overwrite one that the group has.
pub(super) fn store(
    head: Head,
    records: &[Record],
    level: u8,
) -> Result<(Stored, Vec<u8>), NotASegment> {
    let (Some(first), Some(last)) = (records.first(), records.last()) else {
        return Err(NotASegment("no records"));
    };
    let bytes = encode(head, records)?;
    let hash = hash(&bytes);
    let mut id = [0; 16];
    id.copy_from_slice(&hash[..16]);
    let stored = Stored {
        tenant: head.tenant,
        object: CompositionId(uuid::Builder::from_custom_bytes(id).into_uuid()),
        hash,
        ended_ms: (first.at_ms, last.at_ms),
        sequences: (first.sequence, last.sequence),
        level,
        records: records.len() as u64,
        bytes: bytes.len() as u64,
    };
    Ok((stored, bytes))
}

#[cfg(test)]
pub(crate) mod tests;
