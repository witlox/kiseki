//! The node's task that writes records to its [`Spool`], and tells the audit group.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::NodeId;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use uuid::Uuid;

use super::places::{Full, InSpool, SpoolRoom};
use super::record::Record;
use super::recorder::{Begun, By, Recorder, Taken};
use super::ship::{Group, Objects, Shipper};
use super::spool::{Closed, Spool};

/// How often things are done.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Records are in memory only for as long. A crash of the process loses them.
    pub write: Duration,
    /// And not on the disk for certain for as long. A crash of the machine loses them.
    pub sync: Duration,
    /// A file is handed over after this time: at most a sixth of `δ_A`.
    pub cut: Duration,
    /// Or when it has this many bytes.
    pub cut_bytes: u64,
    /// How long a node that stops waits for the requests that have begun.
    pub close: Duration,
    /// How long a node that stops tries to hand over what it has. The rest is for its
    /// next start.
    pub stop: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            write: Duration::from_millis(200),
            sync: Duration::from_secs(1),
            cut: Duration::from_secs(10),
            cut_bytes: 16 << 20,
            close: Duration::from_secs(2),
            stop: Duration::from_secs(5),
        }
    }
}

/// The running tasks.
#[derive(Debug)]
pub struct Writer {
    /// Where requests leave their records.
    pub recorder: Arc<Recorder>,
    /// When the audit log last took a file of this node, or the node started.
    pub taken_ms: Arc<AtomicU64>,
    stop: watch::Sender<bool>,
    done: JoinHandle<()>,
}

impl Writer {
    /// Open the spool in `dir`, and begin. `room` is how many records may be in memory.
    ///
    /// # Errors
    /// The disk's.
    pub fn start<G: Group + Clone, O: Objects>(
        node: NodeId,
        dir: &Path,
        room: usize,
        pace: Pace,
        (group, objects): (G, O),
        room_of_spool: RoomOfSpool,
        now_ms: fn() -> u64,
    ) -> std::io::Result<Self> {
        let (spool, left) = Spool::open(dir, now_ms())?;
        let start = spool.start();
        let recorder = Recorder::new(room, start.incarnation, spool.complete_to_ms(), now_ms);
        let mut work = Work::new(spool, room_of_spool);
        // What earlier starts left may be too much already.
        recorder.set_full(By::Spool, work.full()?.0);
        let (stop, stopped) = watch::channel(false);
        let (to_ship, files) = mpsc::unbounded_channel();
        let (to_tell, begun) = mpsc::unbounded_channel();
        for file in left {
            let _ = to_ship.send(file);
        }
        let telling = tokio::spawn(tell(group.clone(), (node, start.spool), begun));
        let shipper = Shipper::new(node, group, objects, now_ms);
        let taken_ms = Arc::new(AtomicU64::new(now_ms()));
        let mut shipping = tokio::spawn(ship(shipper, files, (taken_ms.clone(), now_ms)));
        let writing = Writing {
            recorder: recorder.clone(),
            pace,
            to_ship,
            to_tell,
            telling: telling.abort_handle(),
        };
        let done = tokio::spawn(async move {
            // Its end of the channel is gone after this.
            writing.run(work, stopped).await;
            let in_time = tokio::time::timeout(pace.stop, &mut shipping);
            if in_time.await.is_err() {
                shipping.abort();
            }
        });
        Ok(Self {
            recorder,
            taken_ms,
            stop,
            done,
        })
    }

    /// Stop in order. No request can begin any more ([`Recorder::close`]), and the process
    /// has to end.
    pub async fn stop(self) {
        self.stop.send_replace(true);
        let _ = self.done.await;
    }
}

async fn ship<G: Group, O: Objects>(
    mut shipper: Shipper<G, O>,
    mut files: mpsc::UnboundedReceiver<Closed>,
    (taken_ms, now_ms): (Arc<AtomicU64>, fn() -> u64),
) {
    while let Some(file) = files.recv().await {
        if shipper.ship(&file).await {
            taken_ms.store(now_ms(), Ordering::Relaxed);
        }
    }
}

/// So that a command fits in a message, however long the names of the people are.
const AT_ONCE: usize = 512;

/// Requests that wait at the same time share a command.
async fn tell<G: Group>(
    group: G,
    (node, spool): (NodeId, Uuid),
    mut begun: mpsc::UnboundedReceiver<Begun>,
) {
    let mut waiting = Vec::new();
    while begun.recv_many(&mut waiting, AT_ONCE).await > 0 {
        // Who gave up was refused, and that the group knows of it says nothing.
        waiting.retain(|b| !b.given_up());
        let records: Vec<Record> = waiting.iter().map(|b| b.record.clone()).collect();
        if records.is_empty() {
            continue;
        }
        match group.begun(node, spool, records).await {
            Ok(refused) => {
                // Those are dropped, which refuses their requests.
                waiting.retain(|b| !refused.contains(&b.record.tenant));
                waiting.drain(..).for_each(Begun::recorded);
            }
            Err(error) => {
                tracing::warn!(
                    count = waiting.len(),
                    %error,
                    "operations are refused: the audit log did not take the records of them"
                );
                waiting.clear();
            }
        }
    }
}

/// Asked each time a file is closed.
pub type RoomOfSpool = Box<dyn Fn() -> SpoolRoom + Send>;

struct Writing {
    recorder: Arc<Recorder>,
    pace: Pace,
    to_ship: mpsc::UnboundedSender<Closed>,
    to_tell: mpsc::UnboundedSender<Begun>,
    telling: AbortHandle,
}

/// What is done on a thread that may block.
struct Work {
    spool: Spool,
    /// Taken from the recorder and not in the spool yet.
    rest: Option<Taken>,
    /// Since when something is not on the disk for certain.
    unsynced: Option<Instant>,
    /// When the file was begun, or when it was last tried to close it.
    begun: Instant,
    /// It was tried since the file was begun, so its size is no reason to try again.
    tried: bool,
    /// So many records of each tenant are in it.
    records: BTreeMap<Uuid, u64>,
    in_spool: InSpool,
    room: RoomOfSpool,
}

impl Writing {
    async fn run(self, mut work: Work, mut stopped: watch::Receiver<bool>) {
        loop {
            let stop = tokio::select! {
                _ = stopped.wait_for(|s| *s) => true,
                () = self.recorder.awaited() => false,
                () = tokio::time::sleep(self.pace.write) => false,
            };
            if stop {
                // Who waits for the group is refused, however long that takes to answer.
                self.telling.abort();
            }
            let all_ended = stop && self.recorder.close(self.pace.close).await;
            let took = work.rest.is_none();
            if took {
                let mut taken = self.recorder.take();
                for begun in std::mem::take(&mut taken.begun) {
                    let _ = self.to_tell.send(begun);
                }
                work.rest = Some(taken);
            }
            let pace = self.pace;
            let done = tokio::task::spawn_blocking(move || {
                let done = work.step(pace);
                (work, done)
            });
            let Ok((back, done)) = done.await else {
                // It panicked: the spool is gone with it.
                tracing::error!("the audit spool's writer ended: operations leave no records");
                return;
            };
            work = back;
            self.recorder.spooled(done.written);
            if let Some(full) = done.full {
                self.recorder.set_full(By::Spool, full);
            }
            if let Some(file) = done.closed {
                let _ = self.to_ship.send(file);
            }
            if let Some(error) = done.error {
                tracing::error!(%error, "the audit spool cannot be written: it is tried again");
            }
            // What the disk did not take before is there now, and what came since is not.
            let more = !took && work.rest.is_none();
            if stop && !more {
                // Without its end, the next start says that something may be missing.
                if all_ended {
                    self.end(work).await;
                }
                return;
            }
        }
    }

    /// The last file, which says that nothing is missing after it.
    async fn end(&self, work: Work) {
        if work.rest.is_some() {
            // The disk does not take them. The next start sees that the file has no end.
            return;
        }
        match tokio::task::spawn_blocking(move || work.spool.end()).await {
            Ok(Ok(file)) => {
                let _ = self.to_ship.send(file);
            }
            Ok(Err(error)) => tracing::error!(%error, "the audit spool cannot be closed"),
            Err(_) => {}
        }
    }
}

#[derive(Default)]
struct Done {
    /// So many records are in the spool now.
    written: usize,
    closed: Option<Closed>,
    /// Who gets no place from now on, if it was looked at.
    full: Option<Full>,
    error: Option<std::io::Error>,
}

impl Work {
    fn new(spool: Spool, room: RoomOfSpool) -> Self {
        Self {
            spool,
            rest: None,
            unsynced: None,
            begun: Instant::now(),
            tried: false,
            records: BTreeMap::new(),
            in_spool: InSpool::default(),
            room,
        }
    }

    /// Who gets no place, and whether a file before the one that is written to is still there.
    fn full(&mut self) -> std::io::Result<(Full, bool)> {
        let (files, bytes) = self.spool.there()?;
        self.in_spool.keep(&files);
        // One after it is left of an attempt to begin it, and nobody will take that.
        let open = self.spool.closed().id.place();
        let waits = files.iter().any(|file| *file < open);
        Ok((self.in_spool.full(bytes, (self.room)()), waits))
    }

    fn step(&mut self, pace: Pace) -> Done {
        let mut done = Done::default();
        done.error = self.try_step(pace, &mut done).err();
        done
    }

    fn try_step(&mut self, pace: Pace, done: &mut Done) -> std::io::Result<()> {
        if let Some(rest) = &self.rest {
            // A file that stays open grows by what is new only.
            let stays = self.tried && self.begun.elapsed() < pace.cut;
            if !(stays && self.spool.remember(rest)) {
                self.spool.append(rest)?;
            }
            done.written = rest.records.len();
            for record in &rest.records {
                *self.records.entry(record.tenant.0).or_default() += 1;
            }
            if done.written > 0 || !rest.lost.is_empty() {
                self.unsynced.get_or_insert_with(Instant::now);
            }
            self.rest = None;
        }
        let is_long = self.spool.written() >= pace.cut_bytes && !self.tried;
        if is_long || self.begun.elapsed() >= pace.cut {
            // Also if the disk fails: not again at once, since each time says what was lost.
            (self.begun, self.tried) = (Instant::now(), true);
            let (full, waits) = self.full()?;
            done.full = Some(full);
            // Nobody gets a place, and the files before this one are not handed over: the next
            // would have nothing but what is lost. One file says that once, however long it is.
            if done.full == Some(Full::All) && waits && self.records.is_empty() {
                return Ok(());
            }
            let bytes = self.spool.of_records();
            let closed = self.spool.cut()?;
            self.tried = false;
            let records = std::mem::take(&mut self.records);
            self.in_spool.add(closed.id.place(), bytes, &records);
            done.closed = Some(closed);
            self.unsynced = None;
            done.full = Some(self.full()?.0);
        } else if self
            .unsynced
            .is_some_and(|since| since.elapsed() >= pace.sync)
        {
            self.spool.sync()?;
            self.unsynced = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
