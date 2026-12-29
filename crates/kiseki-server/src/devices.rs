//! The data devices of this node: what they are, and how one is emptied (ADR-050 rev 3).
//!
//! What moves the data is [`Evacuator`]. This decides when it goes on, how fast, and what
//! becomes of what the device does not give any more, and it keeps the audit log up.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt as _;
use kiseki_audit::{audit_text, AuditText, Named};
use kiseki_block::{PlaceState, Shown};
use kiseki_chunk::persistent_store::{
    DeviceError, DeviceId, Emptied, Evacuator, Forgot, Left, OnIt, Pass, Step,
};
use kiseki_chunk::AsyncChunkOps;
use kiseki_chunk_cluster::{LiveRows, ScrubScheduler, Wanted};
use kiseki_common::ids::ChunkId;
use kiseki_common::locks::LockOrDie as _;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::drain_driver::node_lifecycle_event;
use crate::shared_disk::{hardware, Hardware};
use crate::tuning::TuningStore;

/// Between two looks at what a device does not give.
const WAIT: Duration = Duration::from_secs(30);
/// After something failed.
const AGAIN: Duration = Duration::from_secs(10);
/// So many chunks are asked for at the same time.
const AT_ONCE: usize = 8;
/// Segments of the audit log may take one part in so many of the devices (I-A8).
const SEGMENTS: u64 = 10;
/// Whose doing it is in the audit log.
const ACTOR: &str = "device-evacuation";

/// What cannot be read from a device that is emptied, in copies and fragments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unreadable {
    /// It is stored again when the nodes for it are there.
    pub waits: u64,
    /// No node that answers has the chunk.
    pub lost: u64,
    /// The cluster does not need it, and nothing is reclaimed while a retention hold is on
    /// anything.
    pub held: u64,
    /// No object uses it. It can be of an upload that goes on, so it stays for a while.
    pub not_asked_for: u64,
}

/// How far the evacuation is.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// Since the node started.
    pub moved: OnIt,
    /// As of the last look.
    pub unreadable: Unreadable,
    /// Why it does not go on.
    pub problem: String,
}

#[derive(Default)]
struct Now {
    /// The device. `None`: a former run of the node began it.
    of: Option<DeviceId>,
    /// What the operator asked for. 0: as the cluster's setting says.
    megabytes: u64,
    progress: Progress,
}

/// What the worker needs of the node.
pub struct Around {
    /// The node's number.
    pub node: u64,
    /// Of `KISEKI_RAW_DEVICES`, or the file that stands in for them. Of what opened.
    pub paths: HashMap<DeviceId, PathBuf>,
    /// `KISEKI_DATA_DIR`.
    pub data_dir: PathBuf,
    /// The store that the devices are of.
    pub chunks: Arc<dyn AsyncChunkOps>,
    /// Every change of a device's state is there before it happens (I-D2).
    pub audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    /// Says how fast.
    pub tuning: TuningStore,
    /// Stores again what a device does not give.
    pub scrub: Arc<ScrubScheduler>,
    /// What no object has asked for in all this time belongs to an upload that was given up.
    pub orphan_after: Duration,
}

/// Since when nothing asks for a chunk that cannot be read.
type NotAskedFor = HashMap<ChunkId, Instant>;

/// What is told of a device when it is not there any more.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Was {
    path: PathBuf,
    hardware: Hardware,
}

/// Why a device is not emptied.
#[derive(Debug, thiserror::Error)]
pub enum NotBegun {
    /// The audit log's segments may not come over their part of the devices that stay (I-A8).
    #[error(
        "the audit log's segments take {taken} bytes, and may take {room} of the devices that \
         stay (I-A8): add a device, or drain the node"
    )]
    Segments {
        /// On all devices.
        taken: u64,
        /// A tenth of those that stay.
        room: u64,
    },
    /// The store's reasons.
    #[error(transparent)]
    Device(#[from] DeviceError),
}

/// The devices of the persistent chunk store.
pub struct Devices {
    /// By [`written`].
    known: HashMap<String, Was>,
    evacuator: Arc<Evacuator>,
    around: Around,
    now: Mutex<Now>,
    changed: Notify,
}

/// A device's state as I-D2 names it. One that is not there is shown as failed.
#[must_use]
pub fn state_of(shown: &Shown) -> &'static str {
    match shown.place.state {
        PlaceState::Healthy if shown.usage.is_none() => "failed",
        PlaceState::Healthy => "healthy",
        PlaceState::Evacuating => "evacuating",
        PlaceState::Removed => "removed",
    }
}

/// The id as it is written.
#[must_use]
pub fn written(device: &DeviceId) -> String {
    uuid::Uuid::from_bytes(*device).to_string()
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        // It panicked, or the runtime ends.
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => std::future::pending().await,
    }
}

impl Devices {
    /// Nothing happens until [`Self::run`] does.
    #[must_use]
    pub fn new(evacuator: Evacuator, around: Around) -> Arc<Self> {
        Arc::new(Self {
            known: known(&evacuator, &around),
            evacuator: Arc::new(evacuator),
            around,
            now: Mutex::default(),
            changed: Notify::new(),
        })
    }

    /// Of this node.
    #[must_use]
    pub fn node(&self) -> u64 {
        self.around.node
    }

    /// All that the store had, in the order of their places.
    #[must_use]
    pub fn all(&self) -> Vec<Shown> {
        self.evacuator.devices()
    }

    /// The device that is written so, if it is of this node.
    #[must_use]
    pub fn named(&self, written: &str) -> Option<Shown> {
        let id = uuid::Uuid::parse_str(written).ok()?.into_bytes();
        self.all().into_iter().find(|s| s.place.device_id == id)
    }

    /// As configured, or as it was when the device was there last.
    #[must_use]
    pub fn path(&self, device: &DeviceId) -> Option<&PathBuf> {
        Some(&self.known.get(&written(device))?.path)
    }

    /// What the device is, or was when it was there last. May block.
    #[must_use]
    pub fn hardware(&self, device: &DeviceId) -> Option<Hardware> {
        let was = &self.known.get(&written(device))?.hardware;
        Some(was.as_of(self.at_its_path(device)))
    }

    /// `None`: the node does not have it open.
    fn at_its_path(&self, device: &DeviceId) -> Option<Hardware> {
        let path = self.around.paths.get(device)?;
        let others = self
            .all()
            .into_iter()
            .filter(|s| s.place.device_id != *device && s.place.state != PlaceState::Removed);
        let others = others.filter_map(|s| {
            let id = s.place.device_id;
            let path = self.around.paths.get(&id)?;
            Some((format!("device {}", written(&id)), path.clone()))
        });
        let mut others: Vec<_> = others.collect();
        others.push(("KISEKI_DATA_DIR".to_owned(), self.around.data_dir.clone()));
        others.push(("the system".to_owned(), PathBuf::from("/")));
        Some(hardware(path, &others))
    }

    /// How far the evacuation is.
    #[must_use]
    pub fn progress(&self) -> Progress {
        self.now().progress.clone()
    }

    /// What the records have on the device.
    ///
    /// # Errors
    /// They cannot be read.
    pub async fn on_it(&self, device: DeviceId) -> Result<OnIt, DeviceError> {
        let evacuator = Arc::clone(&self.evacuator);
        Ok(blocking(move || evacuator.on_it(&device)).await?)
    }

    fn now(&self) -> std::sync::MutexGuard<'_, Now> {
        self.now.lock().lock_or_die("devices.now")
    }

    /// From now on the device is emptied, with so many megabytes a second, or as many as the
    /// cluster's setting says if that is 0.
    ///
    /// # Errors
    /// Why not, and then it is as it was.
    pub async fn evacuate(
        self: &Arc<Self>,
        device: DeviceId,
        megabytes: u64,
    ) -> Result<(), NotBegun> {
        self.segments_have_room_without(device).await?;
        // Also if nobody waits for it any more.
        let this = Arc::clone(self);
        let begun = blocking(move || {
            this.evacuator.begin(&device)?;
            *this.now() = Now {
                of: Some(device),
                megabytes,
                progress: Progress::default(),
            };
            this.changed.notify_one();
            Ok::<_, DeviceError>(())
        });
        Ok(begun.await?)
    }

    /// The audit log's segments may not come over their part of the devices that stay (I-A8).
    async fn segments_have_room_without(&self, device: DeviceId) -> Result<(), NotBegun> {
        let devices = self.around.chunks.segments_on_devices().await;
        let taken: u64 = devices.iter().map(|d| d.taken).sum();
        let leave = devices.iter().any(|d| d.device_id == device && d.taken > 0);
        let stay = devices.iter().filter(|d| d.device_id != device);
        let room = stay.map(|d| d.total).sum::<u64>() / SEGMENTS;
        if leave && taken > room {
            return Err(NotBegun::Segments { taken, room });
        }
        Ok(())
    }

    /// The device takes data again.
    ///
    /// # Errors
    /// Why not, and then it is as it was.
    pub async fn cancel(self: &Arc<Self>, device: DeviceId) -> Result<(), DeviceError> {
        let this = Arc::clone(self);
        blocking(move || {
            this.evacuator.cancel(&device)?;
            this.changed.notify_one();
            // Nobody waits for this: it can be a whole device.
            let evacuator = Arc::clone(&this.evacuator);
            tokio::task::spawn_blocking(move || evacuator.serve_what_can_be_read());
            Ok(())
        })
        .await
    }

    /// Whether the device may be taken out of the machine (I-D5).
    ///
    /// # Errors
    /// Which of the two is missing.
    pub async fn may_be_taken_out(&self, device: DeviceId) -> Result<(), DeviceError> {
        let evacuator = Arc::clone(&self.evacuator);
        blocking(move || evacuator.may_be_taken_out(&device)).await
    }

    fn evacuating(&self) -> Option<DeviceId> {
        let mut all = self.all().into_iter();
        let it = all.find(|s| s.place.state == PlaceState::Evacuating);
        it.map(|s| s.place.device_id)
    }

    /// Empties what is to be emptied, also what a former run of the node began.
    pub async fn run(self: Arc<Self>) {
        let work = async {
            loop {
                match self.evacuating() {
                    Some(device) => self.empty(device).await,
                    None => self.changed.notified().await,
                }
            }
        };
        tokio::join!(self.tell_who_is_missing(), work);
    }

    /// Until the device is given up, or takes data again.
    async fn empty(&self, device: DeviceId) {
        tracing::info!(device = written(&device), "a device is being emptied");
        let mut pass = Pass::default();
        let mut not_asked_for = NotAskedFor::new();
        loop {
            let began = Instant::now();
            let megabytes = self.megabytes().await;
            if megabytes == 0 {
                self.stuck("the cluster's rebalance_rate_mb_s is 0".to_owned());
                self.pause(AGAIN).await;
                if self.evacuating() != Some(device) {
                    return;
                }
                continue;
            }
            let evacuator = Arc::clone(&self.evacuator);
            let (back, step) = blocking(move || {
                let step = evacuator.step(&device, &mut pass);
                (pass, step)
            })
            .await;
            pass = back;
            let until = match step {
                Ok(Step::Moved(moved)) => {
                    let mut now = self.now();
                    now.progress.problem.clear();
                    now.progress.moved.records += moved.records;
                    now.progress.moved.bytes += moved.bytes;
                    began + Duration::from_micros(moved.bytes / megabytes)
                }
                Ok(Step::Waiting(_)) => {
                    pass = Pass::default();
                    let some = self.store_again(device, &mut not_asked_for).await;
                    Instant::now() + if some { Duration::from_secs(1) } else { WAIT }
                }
                Ok(Step::Empty(emptied)) => match self.give_up(device, emptied).await {
                    Ok(()) => return,
                    Err(why) => {
                        pass = Pass::default();
                        self.stuck(why);
                        Instant::now() + AGAIN
                    }
                },
                Err(DeviceError::Order { .. } | DeviceError::Unknown) => return,
                Err(e) => {
                    pass = Pass::default();
                    self.stuck(e.to_string());
                    Instant::now() + AGAIN
                }
            };
            self.pause(until.saturating_duration_since(Instant::now()))
                .await;
        }
    }

    async fn pause(&self, time: Duration) {
        tokio::select! {
            () = tokio::time::sleep(time) => {}
            () = self.changed.notified() => {}
        }
    }

    async fn megabytes(&self) -> u64 {
        let asked = self.now().megabytes;
        if asked > 0 {
            return asked;
        }
        u64::from(self.around.tuning.get().await.rebalance_rate_mb_s)
    }

    fn stuck(&self, why: String) {
        let mut now = self.now();
        if now.progress.problem != why {
            tracing::warn!(why, "a device that is emptied has to wait");
            now.progress.problem = why;
        }
    }

    /// What the device does not give is stored again from other nodes, and what the cluster
    /// does not need any more is dropped. Whether there is less of it now.
    async fn store_again(&self, device: DeviceId, since: &mut NotAskedFor) -> bool {
        let rows = match self.around.scrub.live_rows().await {
            Ok(rows) => rows,
            Err(e) => {
                self.stuck(format!("which chunks are in use cannot be told: {e}"));
                return false;
            }
        };
        let (mut walk, mut count, mut less) = (Pass::default(), Unreadable::default(), false);
        let (before, now) = (std::mem::take(since), Instant::now());
        loop {
            let evacuator = Arc::clone(&self.evacuator);
            let (back, left) = blocking(move || {
                let left = evacuator.left(&device, &mut walk);
                (walk, left)
            })
            .await;
            walk = back;
            let left = match left {
                Ok(left) => left,
                Err(e) => {
                    self.stuck(e.to_string());
                    return less;
                }
            };
            if left.is_empty() {
                break;
            }
            let looked = left.into_iter().map(|one| {
                let first = before.get(&one.chunk_id()).copied().unwrap_or(now);
                self.look_after(one, &rows, first)
            });
            let mut looked = futures::stream::iter(looked).buffer_unordered(AT_ONCE);
            while let Some(what) = looked.next().await {
                match what {
                    What::Gone => less = true,
                    What::Waits => count.waits += 1,
                    What::Lost => count.lost += 1,
                    What::Held => count.held += 1,
                    What::NotAskedFor(chunk, first) => {
                        count.not_asked_for += 1;
                        since.insert(chunk, first);
                    }
                }
            }
            if self.evacuating() != Some(device) {
                return less;
            }
        }
        let mut now = self.now();
        now.progress.unreadable = count;
        now.progress.problem.clear();
        less
    }

    /// `first`: when it was found for the first time that nothing asks for it, or now.
    async fn look_after(&self, one: Left, rows: &LiveRows, first: Instant) -> What {
        match self.around.scrub.store_again(rows, one.chunk_id()).await {
            Wanted::Stored => What::Gone,
            Wanted::Waits => What::Waits,
            Wanted::Lost => What::Lost,
            Wanted::NotAskedFor if first.elapsed() < self.around.orphan_after => {
                What::NotAskedFor(one.chunk_id(), first)
            }
            // It can be a part of an upload that goes on for longer than that.
            Wanted::NotAskedFor if !self.around.scrub.may_go(rows, one.chunk_id()).await => {
                What::Lost
            }
            Wanted::NotAskedFor | Wanted::No => {
                let evacuator = Arc::clone(&self.evacuator);
                match blocking(move || evacuator.forget(&one)).await {
                    Ok(Forgot::Yes) => What::Gone,
                    Ok(Forgot::Held) => What::Held,
                    // It is moved in the next pass.
                    Ok(Forgot::ThereAgain) => What::Waits,
                    Err(e) => {
                        tracing::warn!(error = %e, "a record of an emptied device stays");
                        What::Waits
                    }
                }
            }
        }
    }

    /// The device is empty, and is not used any more. The audit log has that first (I-D2).
    async fn give_up(&self, device: DeviceId, emptied: Emptied) -> Result<(), String> {
        let id = written(&device);
        let what = audit_text![
            "device ",
            Named(&id),
            ": Evacuating -> Removed (nothing is on it)"
        ];
        let asked = self.record(audit_text![&what, ": requested"]).await;
        asked.map_err(|e| format!("the audit log does not take that the device is empty: {e}"))?;
        let evacuator = Arc::clone(&self.evacuator);
        let done = blocking(move || evacuator.finish(&emptied)).await;
        let outcome = match &done {
            Ok(()) => ": applied",
            Err(DeviceError::NotSynced { .. }) => ": outcome not known",
            Err(_) => ": refused",
        };
        if let Err(e) = self.record(audit_text![what, outcome]).await {
            tracing::warn!(error = %e, device = id, "audit: outcome record failed");
        }
        done.map_err(|e| e.to_string())?;
        tracing::info!(device = id, "the device is empty, and is not used any more");
        let mut now = self.now();
        // Another evacuation may have begun since.
        if now.of.is_none_or(|of| of == device) {
            *now = Now::default();
        }
        Ok(())
    }

    async fn record(&self, what: AuditText) -> Result<(), kiseki_audit::error::AuditError> {
        let event = node_lifecycle_event(self.around.node, ACTOR, what);
        self.around.audit.append_committed(event).await
    }

    /// I-D2: that a device is not there, and that it is back, goes to the audit log, once.
    async fn tell_who_is_missing(&self) {
        let note = self.around.data_dir.join("devices-missing");
        let told = std::fs::read_to_string(&note).unwrap_or_default();
        let told: BTreeSet<String> = told.lines().map(str::to_owned).collect();
        let used = self.all().into_iter();
        let used = used.filter(|s| s.place.state != PlaceState::Removed);
        let (there, missing): (Vec<_>, Vec<_>) = used.partition(|s| s.usage.is_some());
        let ids = |of: &[Shown]| -> BTreeSet<String> {
            of.iter().map(|s| written(&s.place.device_id)).collect()
        };
        let (there, missing) = (ids(&there), ids(&missing));
        let gone = missing.difference(&told).map(|id| (id, " is not there"));
        let back = there.intersection(&told).map(|id| (id, " is there again"));
        for (id, what) in gone.chain(back) {
            let of = self.around.node;
            let what = audit_text!["device ", Named(id), " of node ", of, what];
            while let Err(e) = self.record(what.clone()).await {
                tracing::warn!(error = %e, "audit: a missing device is not on record yet");
                tokio::time::sleep(AGAIN).await;
            }
        }
        if missing != told {
            let lines = missing.into_iter().collect::<Vec<_>>().join("\n");
            if let Err(e) = keep(&note, &lines) {
                tracing::warn!(error = %e, "that a device is missing is told again next time");
            }
        }
    }
}

/// What is known of the store's devices, kept for the time when one is not there.
fn known(evacuator: &Evacuator, around: &Around) -> HashMap<String, Was> {
    let note = around.data_dir.join("devices-known");
    let before = std::fs::read_to_string(&note).unwrap_or_default();
    let mut known: HashMap<String, Was> = serde_json::from_str(&before).unwrap_or_default();
    let all = evacuator.devices();
    let all: BTreeSet<_> = all.iter().map(|s| written(&s.place.device_id)).collect();
    known.retain(|id, _| all.contains(id));
    for (id, path) in &around.paths {
        let hardware = hardware(path, &[]);
        let path = path.clone();
        known.insert(written(id), Was { path, hardware });
    }
    let now = serde_json::to_string(&known).map_err(std::io::Error::other);
    if let Err(e) = now.and_then(|now| keep(&note, &now)) {
        tracing::warn!(error = %e, "where the devices are is not kept for the next start");
    }
    known
}

/// The note is this from now on, or as it was.
fn keep(note: &Path, lines: &str) -> std::io::Result<()> {
    let new = note.with_extension("new");
    std::fs::write(&new, lines).and_then(|()| std::fs::rename(&new, note))
}

/// What came of a record whose bytes the device does not give.
enum What {
    Gone,
    Waits,
    Lost,
    Held,
    /// Since then.
    NotAskedFor(ChunkId, Instant),
}

#[cfg(test)]
mod tests;
