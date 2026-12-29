//! The spool: a node's records on its own disk until they are in a segment.
//!
//! A client does not wait for it (D29b). It is there so that a crash of the process
//! loses what was not written yet, and no more, and so that records have a place while the
//! cluster takes no segment.
//!
//! A file has the records of all tenants, and becomes one segment for each, with the file's
//! number. So a segment that was stored just before a crash is made again from the same
//! records, and is the same.
//!
//! A file is a row of frames: `length | crc32 | what was added at once`. Each frame
//! says up to when nothing is missing. A frame that was cut off by a crash ends the file:
//! what its reader learns is that nothing is known after the frame before. The first
//! frame of a file says where it begins, so that what is missing between two files shows,
//! whatever the reason.
//!
//! A tenant that has no place for its records loses some in every frame, for as long as it
//! takes. That is told where it begins, and how many it were when the file is closed.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::record::Record;
use super::record::{take_tokens, tokens};
use super::recorder::{Lost, Taken};
use super::ship::{FileId, Start};

const ENDING: &str = "spool";
/// Which start of the node was the last one: it stays when no file is left.
const LAST_START: &str = "start";
/// In the name of a file of the first start, in place of the one before.
const NO_START: &str = "first";
/// So many records are in a frame at most.
const FRAME_RECORDS: usize = 10_000;
/// Larger than any frame that [`Spool::append`] writes: a length beyond it is damage.
const FRAME_MAX: usize = 64 << 20;

/// The end of a loss that goes on.
const GOES_ON: u64 = u64::MAX;

#[derive(Serialize)]
struct Adding<'a> {
    complete_to_ms: u64,
    records: &'a [Record],
    lost: &'a [Lost],
    ended: bool,
}

impl Adding<'_> {
    fn framed(&self) -> io::Result<Vec<u8>> {
        let mut body = postcard::to_allocvec(self).map_err(io::Error::other)?;
        body.extend(tokens(self.records).map_err(io::Error::other)?);
        framed(body)
    }
}

#[derive(Deserialize)]
struct Added {
    complete_to_ms: u64,
    records: Vec<Record>,
    lost: Vec<Lost>,
    ended: bool,
}

impl Added {
    fn read(body: &[u8]) -> Option<Self> {
        let (mut added, rest) = postcard::take_from_bytes::<Self>(body).ok()?;
        take_tokens(&mut added.records, rest)?;
        Some(added)
    }
}

/// A file of the spool that nothing is added to any more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed {
    /// Which it is.
    pub id: FileId,
    path: PathBuf,
}

/// What is in a file.
#[derive(Debug, PartialEq, Eq)]
pub struct Contents {
    /// The records, as they were added: each tenant's in the order of their sequences.
    pub records: Vec<Record>,
    /// What could not be kept.
    pub lost: Vec<Lost>,
    /// Everything that ended from the first time and before the second is there, or lost.
    /// `None` if there is no whole frame.
    pub covers: Option<(u64, u64)>,
    /// The node was stopped in order after it: nothing is missing until it began again.
    pub ended: bool,
    /// Something is behind the last whole frame, and cannot be read.
    pub damaged: bool,
}

impl Closed {
    fn at(path: PathBuf) -> Option<Self> {
        if path.extension()? != ENDING {
            return None;
        }
        let mut parts = path.file_stem()?.to_str()?.split('-');
        let start = Start {
            spool: Uuid::parse_str(parts.next()?).ok()?,
            before: match parts.next()? {
                NO_START => None,
                before => Some(before.parse().ok()?),
            },
            incarnation: parts.next()?.parse().ok()?,
        };
        let number = parts.next()?.parse().ok()?;
        let id = FileId { start, number };
        Some(Self { id, path })
    }

    /// Read it.
    ///
    /// # Errors
    /// The disk's.
    pub fn read(&self) -> io::Result<Contents> {
        let bytes = fs::read(&self.path)?;
        let mut contents = Contents {
            records: Vec::new(),
            lost: Vec::new(),
            covers: None,
            ended: false,
            damaged: false,
        };
        let mut going_on = BTreeMap::new();
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let added = body(rest).and_then(|(body, behind)| Some((Added::read(body)?, behind)));
            let Some((added, behind)) = added else {
                contents.damaged = true;
                break;
            };
            contents.records.extend(added.records);
            for lost in added.lost {
                if lost.to_ms == GOES_ON {
                    going_on.insert(lost.tenant.0, lost);
                } else {
                    going_on.remove(&lost.tenant.0);
                    contents.lost.push(lost);
                }
            }
            let from = contents.covers.map_or(added.complete_to_ms, |c| c.0);
            contents.covers = Some((from, added.complete_to_ms));
            contents.ended = added.ended;
            rest = behind;
        }
        // The node crashed before it was told how many.
        let end = contents.covers.map_or(0, |(_, to)| to);
        contents
            .lost
            .extend(going_on.into_values().map(|lost| Lost {
                to_ms: end.max(lost.from_ms.saturating_add(1)),
                ..lost
            }));
        Ok(contents)
    }

    /// Its records are in the audit log.
    ///
    /// # Errors
    /// The disk's. It is no error if it is gone.
    pub fn remove(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    /// It cannot be handed over: it is kept under another name, and nobody asks for it again.
    ///
    /// # Errors
    /// The disk's. It is no error if it is gone.
    pub fn set_aside(&self) -> io::Result<()> {
        match fs::rename(&self.path, self.path.with_extension("aside")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    /// Whether its directory is there. A disk that is not mounted has lost nothing.
    #[must_use]
    pub fn has_place(&self) -> bool {
        self.path.parent().is_some_and(Path::is_dir)
    }
}

/// The last start of the node in `dir`, if it can be read. Without it the files say it,
/// and without those this is a new spool.
fn last_start(dir: &Path, left: &[Closed]) -> Option<Start> {
    let kept = fs::read(dir.join(LAST_START)).ok();
    let kept = kept.and_then(|bytes| frame::<Start>(&bytes));
    kept.or_else(|| left.last().map(|f| f.id.start))
}

/// Keep that `start` was begun, before anything is written in it.
fn keep_start(dir: &Path, start: Start) -> io::Result<()> {
    let new = dir.join("start.new");
    let mut file = File::create(&new)?;
    file.write_all(&framed(
        postcard::to_allocvec(&start).map_err(io::Error::other)?,
    )?)?;
    file.sync_all()?;
    fs::rename(&new, dir.join(LAST_START))?;
    File::open(dir)?.sync_all()
}

/// The first frame of `bytes`.
fn frame<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    postcard::from_bytes(body(bytes)?.0).ok()
}

/// What is in the first frame of `bytes`, and what is behind it.
fn body(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let length = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let sum = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let length = usize::try_from(length).ok().filter(|n| *n <= FRAME_MAX)?;
    let body = bytes.get(8..8 + length)?;
    if crc32fast::hash(body) != sum {
        return None;
    }
    Some((body, &bytes[8 + length..]))
}

/// The spool of this start of the node. One writer.
pub struct Spool {
    dir: PathBuf,
    start: Start,
    number: u64,
    file: File,
    /// The length of the file up to the last whole frame.
    whole: u64,
    /// A frame was cut off by an error, and is still there.
    torn: bool,
    complete_to_ms: u64,
    /// So much of the file says what is lost, and is nobody's.
    of_losses: u64,
    /// What the file says to go on, and how much it is.
    losses: BTreeMap<Uuid, Lost>,
}

impl Spool {
    /// Begin the next start in `dir`. Also gives the files that earlier ones left, the
    /// oldest first: their segments are not in the audit log yet, as far as this
    /// node knows. The new one begins at `now_ms`, or where the last one ended if the
    /// clock went back.
    ///
    /// # Errors
    /// The disk's.
    pub fn open(dir: &Path, now_ms: u64) -> io::Result<(Self, Vec<Closed>)> {
        fs::create_dir_all(dir)?;
        let mut left = Vec::new();
        for entry in fs::read_dir(dir)? {
            left.extend(Closed::at(entry?.path()));
        }
        left.sort_by_key(|f| f.id.place());
        let start = match last_start(dir, &left) {
            Some(last) => Start {
                spool: last.spool,
                before: Some(last.incarnation),
                incarnation: now_ms.max(last.incarnation.saturating_add(1)),
            },
            // The clock, so that a node that lost its disk does not count from the
            // beginning again.
            None => Start {
                spool: Uuid::new_v4(),
                before: None,
                incarnation: now_ms,
            },
        };
        keep_start(dir, start)?;
        let mut begins = now_ms;
        for file in left.iter().rev() {
            // The last one has no whole frame if the node crashed while it was made.
            let covers = file.read().ok().and_then(|contents| contents.covers);
            if let Some((_, to)) = covers {
                // Not if the clock was wrong then, and is corrected.
                if to <= now_ms.saturating_add(super::AHEAD_MS) {
                    begins = begins.max(to);
                }
                break;
            }
        }
        let (file, whole) = create(dir, start, 1, begins)?;
        let spool = Self {
            file,
            dir: dir.to_owned(),
            start,
            number: 1,
            whole,
            torn: false,
            complete_to_ms: begins,
            of_losses: 0,
            losses: BTreeMap::new(),
        };
        Ok((spool, left))
    }

    /// Which start of the node this is.
    #[must_use]
    pub const fn start(&self) -> Start {
        self.start
    }

    /// Everything that ended before this is in the spool or lost. No record may get an
    /// earlier time.
    #[must_use]
    pub const fn complete_to_ms(&self) -> u64 {
        self.complete_to_ms
    }

    /// How much of the file is records, about.
    #[must_use]
    pub const fn of_records(&self) -> u64 {
        self.whole.saturating_sub(self.of_losses)
    }

    /// How much the file has that is written to now.
    #[must_use]
    pub const fn written(&self) -> u64 {
        self.whole
    }

    /// Add what was taken from the recorder.
    /// It outlives the process at once, and the machine after [`Self::sync`].
    ///
    /// # Errors
    /// The disk's: none of it is in the spool, and what was there still is.
    pub fn append(&mut self, taken: &Taken) -> io::Result<()> {
        let new = |lost: &&Lost| !self.losses.contains_key(&lost.tenant.0);
        let begin = taken.lost.iter().filter(new).map(|lost| Lost {
            to_ms: GOES_ON,
            ..*lost
        });
        let begin: Vec<_> = begin.collect();
        self.add(&taken.records, &begin, taken.complete_to_ms, false)?;
        self.lose(&taken.lost);
        Ok(())
    }

    /// Take what says nothing that the file does not say yet, without writing it: no record,
    /// and no loss of a tenant that had none. After a crash the file ends that much earlier.
    /// `false`: it has more than that, and nothing was taken.
    pub fn remember(&mut self, taken: &Taken) -> bool {
        let known = |lost: &Lost| self.losses.contains_key(&lost.tenant.0);
        let is_known = taken.records.is_empty() && taken.lost.iter().all(known);
        if is_known {
            self.lose(&taken.lost);
            self.complete_to_ms = taken.complete_to_ms;
        }
        is_known
    }

    fn lose(&mut self, lost: &[Lost]) {
        for lost in lost {
            let all = self.losses.entry(lost.tenant.0);
            let all = all.and_modify(|all| {
                all.from_ms = all.from_ms.min(lost.from_ms);
                all.to_ms = all.to_ms.max(lost.to_ms);
                all.count = all.count.saturating_add(lost.count);
            });
            all.or_insert(*lost);
        }
    }

    /// How much was lost since this was said last.
    fn tell_losses(&mut self, ended: bool) -> io::Result<()> {
        if !self.losses.is_empty() || ended {
            let losses: Vec<_> = self.losses.values().copied().collect();
            self.add(&[], &losses, self.complete_to_ms, ended)?;
            self.losses.clear();
        }
        Ok(())
    }

    /// The node stops in order: everything that ended has been added. Closes the spool.
    ///
    /// # Errors
    /// The disk's. The next start then takes it for a crash.
    pub fn end(mut self) -> io::Result<Closed> {
        self.tell_losses(true)?;
        self.sync()?;
        Ok(self.closed())
    }

    fn add(
        &mut self,
        mut records: &[Record],
        lost: &[Lost],
        complete_to_ms: u64,
        ended: bool,
    ) -> io::Result<()> {
        if self.torn {
            self.mend()?;
        }
        let mut bytes = Vec::new();
        while records.len() > FRAME_RECORDS {
            let (first, rest) = records.split_at(FRAME_RECORDS);
            bytes.extend(
                Adding {
                    complete_to_ms: self.complete_to_ms,
                    records: first,
                    lost: &[],
                    ended: false,
                }
                .framed()?,
            );
            records = rest;
        }
        bytes.extend(
            Adding {
                complete_to_ms,
                records,
                lost,
                ended,
            }
            .framed()?,
        );
        if let Err(e) = self.file.write_all(&bytes) {
            self.torn = true;
            // What cannot be taken back now is before the next frame is added.
            let _ = self.mend();
            return Err(e);
        }
        self.whole += bytes.len() as u64;
        if !lost.is_empty() {
            let of_losses = postcard::to_stdvec(lost).map_or(0, |bytes| bytes.len());
            self.of_losses += of_losses as u64;
        }
        self.complete_to_ms = complete_to_ms;
        Ok(())
    }

    /// Take a frame back that was cut off: nobody could read what is behind it.
    fn mend(&mut self) -> io::Result<()> {
        self.file.set_len(self.whole)?;
        self.torn = false;
        Ok(())
    }

    /// Wait until the disk has it all.
    ///
    /// # Errors
    /// The disk's.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    pub(super) fn closed(&self) -> Closed {
        let (start, number) = (self.start, self.number);
        Closed {
            id: FileId { start, number },
            path: path(&self.dir, start, number),
        }
    }

    /// Which files of any start are there, and how many bytes all that is there takes, also what
    /// was set aside.
    ///
    /// # Errors
    /// The disk's.
    pub fn there(&self) -> io::Result<(HashSet<(u64, u64)>, u64)> {
        let (mut files, mut bytes) = (HashSet::new(), 0);
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            match entry.metadata() {
                Ok(metadata) => bytes += metadata.len(),
                // It was handed over a moment ago.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
            files.extend(Closed::at(entry.path()).map(|file| file.id.place()));
        }
        Ok((files, bytes))
    }

    /// Close the file, and begin the next.
    ///
    /// # Errors
    /// The disk's: the file is still the one that is written to.
    pub fn cut(&mut self) -> io::Result<Closed> {
        if self.torn {
            self.mend()?;
        }
        self.tell_losses(false)?;
        self.sync()?;
        let number = self.number + 1;
        let (next, whole) = create(&self.dir, self.start, number, self.complete_to_ms)?;
        let closed = self.closed();
        self.file = next;
        self.number = number;
        self.whole = whole;
        self.of_losses = 0;
        Ok(closed)
    }
}

fn path(dir: &Path, start: Start, number: u64) -> PathBuf {
    let spool = start.spool.simple();
    let before = start.before.map(|before| before.to_string());
    let before = before.as_deref().unwrap_or(NO_START);
    dir.join(format!(
        "{spool}-{before}-{}-{number}.{ENDING}",
        start.incarnation
    ))
}

/// A frame as it is on disk.
#[allow(clippy::needless_pass_by_value)] // It is made for this.
fn framed(body: Vec<u8>) -> io::Result<Vec<u8>> {
    let length = u32::try_from(body.len()).ok();
    let length = length.filter(|_| body.len() <= FRAME_MAX);
    let length = length.ok_or_else(|| io::Error::other("too many records at once"))?;
    let mut bytes = Vec::with_capacity(8 + body.len());
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// A file that only this node's user can read: it says who works with what. It has one
/// frame, which says where it begins.
fn create(dir: &Path, start: Start, number: u64, begins: u64) -> io::Result<(File, u64)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut how = OpenOptions::new();
    // Append: after `set_len` a write goes to the new end.
    how.append(true).create_new(true).mode(0o600);
    let path = path(dir, start, number);
    // One that is there is of an attempt that failed below, and has no records.
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = how.open(path)?;
    let first = Adding {
        complete_to_ms: begins,
        records: &[],
        lost: &[],
        ended: false,
    }
    .framed()?;
    file.write_all(&first)?;
    // Whatever comes after a loss of power: a start that nobody knows of leaves no gap.
    file.sync_data()?;
    File::open(dir)?.sync_all()?;
    Ok((file, first.len() as u64))
}

#[cfg(test)]
mod tests;
