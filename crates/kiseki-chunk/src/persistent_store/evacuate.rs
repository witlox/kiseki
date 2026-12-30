//! Emptying one of the store's devices while it runs (ADR-050 rev 3).
//!
//! The device takes nothing new, and what is on it is copied to the others. What is
//! still there is counted from the records, whose number can only fall. No lock of the
//! store is held while a device works.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kiseki_block::{
    AllocError, DeviceBackend as _, DevicePool, Extent, PlaceState, Shown, StorageTier,
    MAX_EXTENT_PAYLOAD_BYTES,
};
use kiseki_common::ids::ChunkId;
use kiseki_common::locks::LockOrDie as _;
use parking_lot::RwLock;

use super::{free_all, part_of, Away, ChunkEntry, ChunkFlusher, PersistentChunkStore};
use crate::crush_placement_kernel::{can_remove_device_state, device_transition_valid};
use crate::error::ChunkError;
use crate::persistent::encoding::{ChunkRecord, FragmentRecord};
use crate::persistent::{Named, Records, Walk};
use crate::reclaim_fence::{Cover, ReclaimFence};
use crate::store::FragmentSet;

/// The UUID in the superblock of a device.
pub type DeviceId = [u8; 16];

/// What one step copies, at most, before it syncs: this many bytes and the rest of the
/// last record, or this many records.
const STEP: (u64, usize) = (32 << 20, 64);

/// Which part of the devices that stay has to be free after an evacuation: one of these.
const STAYS_FREE: u64 = 20;

/// Why a device stays as it is.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// The store never had it.
    #[error("this node has no such device")]
    Unknown,
    /// Its state does not allow it.
    #[error("the device is {from:?}, and does not become {to:?} from there")]
    Order {
        /// What it is.
        from: PlaceState,
        /// What it was to become.
        to: PlaceState,
    },
    /// One device is emptied at a time.
    #[error("device {} is being emptied, and that is done one at a time", uuid::Uuid::from_bytes(*.0))]
    Busy(DeviceId),
    /// The others have not enough room.
    #[error(
        "{needed} bytes are on the device, and the other devices of its kind have room for \
         {room}: add a device, or drain the node"
    )]
    NoRoom {
        /// On the device.
        needed: u64,
        /// On the others.
        room: u64,
    },
    /// Records name it.
    #[error("{} records with {} bytes are still on the device, which is {state:?}", .on_it.records, .on_it.bytes)]
    NotEmpty {
        /// What it is.
        state: PlaceState,
        /// What is there.
        on_it: OnIt,
    },
    /// The state was written, and could not be synced.
    #[error(
        "whether the device is {to:?} after a power loss is not known, since that could not be \
         synced ({why}): try it again"
    )]
    NotSynced {
        /// What it was to become.
        to: PlaceState,
        /// Of the disk.
        why: ChunkError,
    },
    /// The store failed.
    #[error(transparent)]
    Store(#[from] ChunkError),
}

/// What the records have on a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OnIt {
    /// Whole copies and fragments with a part there.
    pub records: u64,
    /// The space they take there.
    pub bytes: u64,
}

impl OnIt {
    fn add(&mut self, named: &Named) {
        self.records += 1;
        let add = |sum: u64, e: &Extent| sum.saturating_add(e.length);
        self.bytes = named.extents.iter().fold(self.bytes, add);
    }
}

/// One walk through the records of the store.
#[derive(Default)]
pub struct Pass {
    /// Which change of a state was the last one when it began.
    begun: Option<u64>,
    walk: Walk,
    left: OnIt,
}

/// What a step came to.
#[derive(Debug)]
pub enum Step {
    /// More is to be done. This much was moved.
    Moved(OnIt),
    /// All records were looked at, and these cannot be read here. They leave the device
    /// when they are stored again from another node, or deleted.
    Waiting(OnIt),
    /// No record names the device, and none that does comes back after a power loss.
    Empty(Emptied),
}

/// That a device was found empty, and has not changed its state since.
#[derive(Debug)]
pub struct Emptied {
    device: DeviceId,
    changes: u64,
}

/// What a record needs to be moved.
enum Found {
    /// How long the bytes of each extent have to be, and where they belong.
    Here(Vec<u64>, Option<StorageTier>),
    /// They are known not to be readable.
    NotReadable,
    /// It does not name these places any more.
    Gone,
}

struct Copy<'a> {
    named: &'a Named,
    to: Vec<Extent>,
}

/// A record whose bytes the device does not give. It is all that is left of a copy or a
/// fragment here.
#[derive(Debug)]
pub struct Left {
    named: Named,
}

/// What [`Evacuator::forget`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forgot {
    /// The record is gone.
    Yes,
    /// Nothing may be reclaimed on this node now (I-C2b).
    Held,
    /// The record is another one by now, or the bytes can be read again.
    ThereAgain,
}

impl Left {
    /// Of which chunk it is.
    #[must_use]
    pub fn chunk_id(&self) -> ChunkId {
        self.named.chunk_id
    }
}

/// Changes the state of devices, and empties one.
pub struct Evacuator {
    store: Arc<RwLock<PersistentChunkStore>>,
    pool: Arc<DevicePool>,
    records: Records,
    flusher: ChunkFlusher,
    /// One change of a state at a time.
    /// Has the number of the last change after which the device that it closed was synced.
    changing: Mutex<Option<u64>>,
    changes: AtomicU64,
    fence: Option<Arc<ReclaimFence>>,
}

impl Evacuator {
    /// Of the store behind a [`SyncBridge`](crate::SyncBridge), whose lock every write has
    /// from before it chooses a device until its record is in memory. Only `keep_durably` lets go of
    /// it while the disk works, so it looks at the device's state again before it records. See
    /// [`SyncBridge::evacuator`](crate::SyncBridge::evacuator).
    pub(crate) fn new(
        store: Arc<RwLock<PersistentChunkStore>>,
        fence: Option<Arc<ReclaimFence>>,
    ) -> Self {
        let (pool, records, flusher) = {
            let store = store.read();
            (
                Arc::clone(&store.pool),
                store.meta.records(),
                store.flusher(),
            )
        };
        Self {
            store,
            pool,
            records,
            flusher,
            changing: Mutex::new(None),
            changes: AtomicU64::new(0),
            fence,
        }
    }

    /// The store's devices, in the order of their places.
    #[must_use]
    pub fn devices(&self) -> Vec<Shown> {
        self.pool.all().collect()
    }

    fn state(&self, device: &DeviceId) -> Result<PlaceState, DeviceError> {
        let shown = self.pool.shown(device).ok_or(DeviceError::Unknown)?;
        Ok(shown.place.state)
    }

    fn may_become(&self, device: &DeviceId, to: PlaceState) -> Result<(), DeviceError> {
        let from = self.state(device)?;
        if device_transition_valid(from as u8, to as u8) {
            Ok(())
        } else {
            Err(DeviceError::Order { from, to })
        }
    }

    /// Stores the state, synced. In memory it is as before.
    fn write_down(&self, device: &DeviceId, to: PlaceState) -> Result<(), DeviceError> {
        self.may_become(device, to)?;
        let mut places = self.pool.places();
        for place in places.iter_mut().filter(|p| p.device_id == *device) {
            place.state = to;
        }
        self.changes.fetch_add(1, Ordering::SeqCst);
        // Its journal can have what a failed commit wrote, whatever is read from it now.
        let written = self.store.read().meta.put_devices(&places);
        written.map_err(|why| DeviceError::NotSynced { to, why })
    }

    /// From now on nothing is stored on the device, also after a restart.
    ///
    /// # Errors
    /// [`DeviceError`], and then it is as it was.
    pub fn begin(&self, device: &DeviceId) -> Result<(), DeviceError> {
        let _changing = self.changing.lock().lock_or_die("evacuate.changing");
        self.may_become(device, PlaceState::Evacuating)?;
        let emptied = |s: &Shown| s.place.state == PlaceState::Evacuating;
        if let Some(other) = self.pool.all().find(emptied) {
            return Err(DeviceError::Busy(other.place.device_id));
        }
        self.has_room_without(device)?;
        self.write_down(device, PlaceState::Evacuating)?;
        self.pool.set_state(device, PlaceState::Evacuating);
        Ok(())
    }

    fn has_room_without(&self, device: &DeviceId) -> Result<(), DeviceError> {
        let this = self.pool.shown(device).and_then(|s| s.usage);
        let needed = match &this {
            Some(usage) => usage.used_bytes,
            None => self.on_it(device)?.bytes,
        };
        // Of what kind a device was that is gone, nobody knows.
        let tier = this.map(|usage| StorageTier::of(usage.medium));
        let others = self.pool.all().filter(|s| s.place.device_id != *device);
        let others = others.filter_map(|s| s.usage).filter(|u| u.takes_data);
        let others = others.filter(|u| tier.is_none_or(|t| t == StorageTier::of(u.medium)));
        let (mut free, mut total) = (0u64, 0u64);
        for other in others {
            free = free.saturating_add(other.total_bytes.saturating_sub(other.used_bytes));
            total = total.saturating_add(other.total_bytes);
        }
        let room = free.saturating_sub(total / STAYS_FREE);
        if total == 0 || needed > room {
            return Err(DeviceError::NoRoom { needed, room });
        }
        Ok(())
    }

    /// The device takes data again. What was moved stays where it is. What could not be read is
    /// not served before [`Self::serve_what_can_be_read`].
    ///
    /// # Errors
    /// [`DeviceError`], and then it is as it was.
    pub fn cancel(&self, device: &DeviceId) -> Result<(), DeviceError> {
        let _changing = self.changing.lock().lock_or_die("evacuate.changing");
        self.write_down(device, PlaceState::Healthy)?;
        // Whoever still reads what was moved away has the store's lock. After this nobody
        // does, and the space may be used.
        let _alone = self.store.write();
        self.pool.set_state(device, PlaceState::Healthy);
        Ok(())
    }

    /// What could not be read is served again if it can be now. The rest is as if the node did
    /// not have it: whoever stores the same again stores it, and the cluster repairs it. If it
    /// were served, both would take it for a good copy.
    ///
    /// It reads all of it, which can be a whole device.
    pub fn serve_what_can_be_read(&self) {
        let away = self.store.read().all_away();
        for named in away {
            let found = self.store.read().find(&named);
            let Found::Here(lengths, _) = found else {
                continue;
            };
            let mut parts = named.extents.iter().zip(lengths);
            if parts.all(|(at, length)| self.bytes(at, length).is_some()) {
                self.store.read().can_be_read(&named);
            }
        }
    }

    /// The device was found empty, and that is on record: it is not used any more.
    ///
    /// # Errors
    /// [`DeviceError`], and then it is as it was. Its state may have changed since.
    pub fn finish(&self, emptied: &Emptied) -> Result<(), DeviceError> {
        let _changing = self.changing.lock().lock_or_die("evacuate.changing");
        let device = &emptied.device;
        if emptied.changes != self.changes.load(Ordering::SeqCst) {
            return Err(DeviceError::Order {
                from: self.state(device)?,
                to: PlaceState::Removed,
            });
        }
        self.write_down(device, PlaceState::Removed)?;
        self.pool.set_state(device, PlaceState::Removed);
        Ok(())
    }

    /// Whether the device may be taken out (I-D5).
    ///
    /// # Errors
    /// [`DeviceError::NotEmpty`] says which of the two is missing: that it is given up, or
    /// that nothing is on it.
    pub fn may_be_taken_out(&self, device: &DeviceId) -> Result<(), DeviceError> {
        let state = self.state(device)?;
        let on_it = self.on_it(device)?;
        if can_remove_device_state(state as u8, on_it.records) {
            Ok(())
        } else {
            Err(DeviceError::NotEmpty { state, on_it })
        }
    }

    /// Counts what the records have on the device. As long as it takes data, that may be
    /// more or less already.
    ///
    /// # Errors
    /// The records cannot be read.
    pub fn on_it(&self, device: &DeviceId) -> Result<OnIt, ChunkError> {
        let (mut walk, mut on_it) = (Walk::default(), OnIt::default());
        loop {
            let there = |e: &Extent| self.pool.device_of(e) == *device;
            let some = self.records.next(&mut walk, 1024, there)?;
            if some.is_empty() {
                return Ok(on_it);
            }
            for named in &some {
                on_it.add(named);
            }
        }
    }

    /// Goes on emptying the device. To be called with the same `pass` until it is not
    /// [`Step::Moved`] any more, and then with a new one.
    ///
    /// # Errors
    /// [`DeviceError::Order`] if the device is not being emptied, or any more. Otherwise the
    /// step can be tried again with a new pass.
    pub fn step(&self, device: &DeviceId, pass: &mut Pass) -> Result<Step, DeviceError> {
        let changes = self.go_on(device, pass)?;
        let there = |e: &Extent| self.pool.device_of(e) == *device;
        let (mut batch, mut size) = (Vec::new(), OnIt::default());
        while size.bytes < STEP.0 && batch.len() < STEP.1 {
            let Some(named) = self.records.next(&mut pass.walk, 1, there)?.pop() else {
                break;
            };
            size.add(&named);
            batch.push(named);
        }
        if !batch.is_empty() {
            return Ok(Step::Moved(self.move_all(
                changes,
                &batch,
                &mut pass.left,
            )?));
        }
        if pass.left != OnIt::default() {
            return Ok(Step::Waiting(pass.left));
        }
        // Without this sync a power loss brings back records that name the device.
        self.flusher.flush()?;
        let left = self.on_it(device)?;
        if left != OnIt::default() {
            return Ok(Step::Waiting(left));
        }
        Ok(Step::Empty(Emptied {
            device: *device,
            changes,
        }))
    }

    /// The pass begins, or goes on if the device has been emptied all the time since. Which
    /// change of a state was the last one before it.
    fn go_on(&self, device: &DeviceId, pass: &mut Pass) -> Result<u64, DeviceError> {
        // A device that takes data again while it is set apart would be synced by nobody.
        let mut synced = self.changing.lock().lock_or_die("evacuate.changing");
        let state = self.state(device)?;
        if state != PlaceState::Evacuating {
            return Err(DeviceError::Order {
                from: state,
                to: PlaceState::Removed,
            });
        }
        let changes = self.changes.load(Ordering::SeqCst);
        if *synced != Some(changes) {
            // Who chose this device before it was closed has a record now, or gave up, or will
            // see that it is closed (`keep_durably`).
            drop(self.store.write());
            if let Err(e) = self.pool.sync_apart(device) {
                tracing::warn!(error = %e, "a device that is emptied does not sync");
            }
            *synced = Some(changes);
        }
        if pass.begun != Some(changes) {
            *pass = Pass {
                begun: Some(changes),
                ..Pass::default()
            };
        }
        Ok(changes)
    }

    /// Some of the records that [`Step::Waiting`] is about. None: that was all.
    ///
    /// # Errors
    /// The records cannot be read.
    pub fn left(&self, device: &DeviceId, pass: &mut Pass) -> Result<Vec<Left>, ChunkError> {
        let there = |e: &Extent| self.pool.device_of(e) == *device;
        let some = self.records.next(&mut pass.walk, 1024, there)?;
        Ok(some.into_iter().map(|named| Left { named }).collect())
    }

    /// The cluster does not need this copy or fragment of the node any more: its record goes,
    /// if anything may be reclaimed now. Under the same locks as every other reclaim.
    ///
    /// # Errors
    /// It cannot be removed.
    pub fn forget(&self, left: &Left) -> Result<Forgot, ChunkError> {
        let store = self.store.write();
        let mut done = Ok(Forgot::Held);
        let mut forget = || done = store.forget_unreadable(&left.named);
        match &self.fence {
            // Whose it is, is not asked: any hold may be on it.
            Some(fence) => {
                fence.reclaim(Cover::Holds, &mut forget);
            }
            None => forget(),
        }
        done
    }

    fn move_all(&self, changes: u64, batch: &[Named], left: &mut OnIt) -> Result<OnIt, ChunkError> {
        let failed = self.pool.failed_syncs();
        let mut copies: Vec<Copy<'_>> = Vec::new();
        let given_up = |copies: &[Copy<'_>]| {
            for copy in copies {
                free_all(&*self.pool, &copy.to);
            }
        };
        for named in batch {
            let found = self.store.read().find(named);
            let done = match found {
                Found::Gone => continue,
                Found::NotReadable => Ok(None),
                Found::Here(lengths, tier) => self.copy(named, &lengths, tier),
            };
            match done {
                Ok(Some(to)) => copies.push(Copy { named, to }),
                Ok(None) => {
                    self.store.read().is_not_readable(named);
                    left.add(named);
                }
                Err(e) => {
                    given_up(&copies);
                    return Err(e);
                }
            }
        }
        // A sync of somebody else may have been told about a failed write of ours.
        let synced = self.pool.sync();
        let synced = synced.map_err(|e| ChunkError::Io(e.to_string()));
        if synced.is_err() || self.pool.failed_syncs() != failed {
            given_up(&copies);
            let why = "a device failed while the copies were synced";
            return Err(synced.err().unwrap_or_else(|| ChunkError::Io(why.into())));
        }
        let mut moved = OnIt::default();
        for (i, copy) in copies.iter().enumerate() {
            let store = self.store.read();
            // In another evacuation the same places can have something else.
            let swapped = if self.changes.load(Ordering::SeqCst) == changes {
                store.is_at(copy.named, &copy.to)
            } else {
                Ok(false)
            };
            match swapped {
                Ok(true) => moved.add(copy.named),
                // It was deleted or stored again, or the device is used again.
                Ok(false) => free_all(&*self.pool, &copy.to),
                Err(e) => {
                    // What this copy's record says now is not known, so its space stays.
                    given_up(&copies[i + 1..]);
                    return Err(e);
                }
            }
        }
        Ok(moved)
    }

    fn bytes(&self, at: &Extent, length: u64) -> Option<Vec<u8>> {
        let bytes = self.pool.read(at).ok()?;
        (bytes.len() as u64 == length).then_some(bytes)
    }

    /// The new places of the bytes. `None`: they cannot be read, or are not those of the
    /// record.
    fn copy(
        &self,
        named: &Named,
        lengths: &[u64],
        tier: Option<StorageTier>,
    ) -> Result<Option<Vec<Extent>>, ChunkError> {
        let mut to = Vec::new();
        for (from, length) in named.extents.iter().zip(lengths) {
            // If not, the next pass reads them again.
            let Some(bytes) = self.bytes(from, *length) else {
                free_all(&*self.pool, &to);
                return Ok(None);
            };
            let written = self.alloc(*length, tier).and_then(|extent| {
                to.push(extent);
                self.pool.write(&extent, &bytes)?;
                Ok(())
            });
            if let Err(e) = written {
                free_all(&*self.pool, &to);
                return Err(ChunkError::Io(e.to_string()));
            }
        }
        Ok(Some(to))
    }

    /// As the store does it, without its lock.
    fn alloc(
        &self,
        length: u64,
        tier: Option<StorageTier>,
    ) -> Result<Extent, Box<dyn std::error::Error>> {
        match self.pool.alloc_in_tier(length, tier) {
            Err(AllocError::DeviceFull { .. }) if self.flusher.flush().is_ok() => {
                Ok(self.pool.alloc_in_tier(length, tier)?)
            }
            got => Ok(got?),
        }
    }
}

/// How long the bytes at these places of a chunk are: each is full but the last.
fn lengths(record: &ChunkRecord, of: &[Extent]) -> Option<Vec<u64>> {
    let all = record.extents();
    let length = |extent: &Extent| {
        let at = all.iter().position(|e| e == extent)?;
        let before = MAX_EXTENT_PAYLOAD_BYTES * at as u64;
        let from_here = record.data_bytes.checked_sub(before)?;
        Some(from_here.min(MAX_EXTENT_PAYLOAD_BYTES))
    };
    of.iter().map(length).collect()
}

/// `to` in place of the extents of `named`.
fn renamed(all: &[Extent], named: &Named, to: &[Extent]) -> Vec<Extent> {
    let new = |e: &Extent| {
        let at = named.extents.iter().position(|old| old == e);
        at.map_or(*e, |at| to[at])
    };
    all.iter().map(new).collect()
}

impl PersistentChunkStore {
    fn find(&self, named: &Named) -> Found {
        let id = &named.chunk_id;
        if let Some((index, set)) = named.part {
            let here = self.fragments_of(id, index).into_iter();
            let mut here = here.filter(|f| f.auth_tag == set && named.extents == [f.extent()]);
            if let Some(f) = here.next() {
                return Found::Here(vec![f.data_bytes], self.tier_of(&f.pool_name));
            }
            let away = self.away.lock().lock_or_die("persistent_store.away");
            let mut away = away.get(id).into_iter().flat_map(|a| &a.fragments);
            let Some(f) = away.find(|f| part_of(f) == (index, set)) else {
                return Found::Gone;
            };
            // Maybe this time.
            return if named.extents == [f.extent()] && self.pool.has(&f.extent()) {
                Found::Here(vec![f.data_bytes], self.tier_of(&f.pool_name))
            } else {
                Found::NotReadable
            };
        }
        let of = |entry: &ChunkEntry| {
            let lengths = lengths(&entry.record, &named.extents)?;
            Some((lengths, entry.record.pool_name.clone()))
        };
        let here = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            chunks.get(id).and_then(of)
        };
        let here = here.or_else(|| {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            away.get(id).and_then(|a| a.chunk.as_ref()).and_then(of)
        });
        let Some((lengths, pool)) = here else {
            return Found::Gone;
        };
        Found::Here(lengths, self.tier_of(&pool))
    }

    /// All that is not served.
    fn all_away(&self) -> Vec<Named> {
        let away = self.away.lock().lock_or_die("persistent_store.away");
        let named = |id: &ChunkId, part, extents| Named {
            chunk_id: *id,
            part,
            extents,
        };
        let of = |(id, away): (&ChunkId, &Away)| {
            let whole = away.chunk.iter();
            let whole = whole.map(|c| named(id, None, c.record.extents()));
            let parts = away.fragments.iter();
            let parts = parts.map(|f| named(id, Some(part_of(f)), vec![f.extent()]));
            whole.chain(parts).collect::<Vec<_>>()
        };
        away.iter().flat_map(of).collect()
    }

    /// Its bytes were read just now: it is served, if the record still says so.
    fn can_be_read(&self, named: &Named) {
        let _changing = self.one_at_a_time(&named.chunk_id);
        if matches!(self.find(named), Found::Here(..)) {
            self.serve_again(&named.chunk_id, |part| part == named.part);
        }
    }

    /// The chunk, and those of its fragments that are `wanted`, by [`part_of`], and `None` for
    /// the whole copy, are served again if their devices are there. For who has
    /// [`Self::one_at_a_time`].
    fn serve_again(&self, id: &ChunkId, wanted: impl Fn(Option<(u32, FragmentSet)>) -> bool) {
        let (chunk, fragments) = {
            let mut away = self.away.lock().lock_or_die("persistent_store.away");
            let Some(of_chunk) = away.get_mut(id) else {
                return;
            };
            let whole = |c: &mut ChunkEntry| c.extents.len() == c.record.extents().len();
            let chunk = if wanted(None) {
                of_chunk.chunk.take_if(whole)
            } else {
                None
            };
            let there = |f: &FragmentRecord| wanted(Some(part_of(f))) && self.pool.has(&f.extent());
            let all = std::mem::take(&mut of_chunk.fragments);
            let (back, stay): (Vec<_>, Vec<_>) = all.into_iter().partition(there);
            of_chunk.fragments = stay;
            (chunk, back)
        };
        if let Some(entry) = chunk {
            let pool = entry.record.pool_name.clone();
            if let Some(mut p) = self.pools.get_mut(pool.as_str()) {
                p.used_bytes = p.used_bytes.saturating_add(entry.record.data_bytes);
            }
            let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            chunks.insert(*id, entry);
            drop(chunks);
            self.count_segment(*id, None, &pool);
        }
        for f in fragments {
            let (index, pool) = (f.fragment_index, f.pool_name.clone());
            let all = self.fragments.lock();
            let mut all = all.lock_or_die("persistent_store.fragments");
            all.entry((*id, index)).or_default().push(f);
            drop(all);
            self.count_segment(*id, Some(index), &pool);
        }
    }

    /// The bytes of the record are at `to` now, and synced there. `false`: it does not name
    /// the old places any more, and nothing was changed.
    fn is_at(&self, named: &Named, to: &[Extent]) -> Result<bool, ChunkError> {
        let _changing = self.one_at_a_time(&named.chunk_id);
        // They could be read just now.
        self.serve_again(&named.chunk_id, |part| part == named.part);
        let changed = if let Some((index, set)) = named.part {
            self.fragment_is_at(named, index, set, to[0])?
        } else {
            self.chunk_is_at(named, to)?
        };
        if changed {
            self.release(&named.extents);
        }
        Ok(changed)
    }

    fn fragment_is_at(
        &self,
        named: &Named,
        index: u32,
        set: FragmentSet,
        to: Extent,
    ) -> Result<bool, ChunkError> {
        let of = |f: &FragmentRecord| f.auth_tag == set && named.extents == [f.extent()];
        let mut here = self.fragments_of(&named.chunk_id, index).into_iter();
        let Some(mut record) = here.find(of) else {
            return Ok(false);
        };
        (record.extent_offset, record.extent_length) = (to.offset, to.length);
        self.meta.put_fragment(&record)?;
        let fragments = self.fragments.lock();
        let mut fragments = fragments.lock_or_die("persistent_store.fragments");
        let sets = fragments.get_mut(&(named.chunk_id, index));
        if let Some(old) = sets.and_then(|sets| sets.iter_mut().find(|f| of(f))) {
            *old = record;
        }
        Ok(true)
    }

    fn chunk_is_at(&self, named: &Named, to: &[Extent]) -> Result<bool, ChunkError> {
        let id = &named.chunk_id;
        // With the count and the holds that it has now.
        let with = |entry: &ChunkEntry| {
            lengths(&entry.record, &named.extents)?;
            let mut record = entry.record.clone();
            record.set_extents(&renamed(&record.extents(), named, to));
            Some(record)
        };
        let put = |entry: Option<&mut ChunkEntry>, record: ChunkRecord| {
            if let Some(entry) = entry {
                entry.extents = renamed(&entry.extents, named, to);
                entry.record = record;
            }
        };
        let here = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            chunks.get(id).and_then(with)
        };
        if let Some(record) = here {
            self.meta.put_chunk(&record)?;
            let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            put(chunks.get_mut(id), record);
            return Ok(true);
        }
        let of_away = {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            away.get(id).and_then(|a| a.chunk.as_ref()).and_then(with)
        };
        let Some(record) = of_away else {
            return Ok(false);
        };
        self.meta.put_chunk(&record)?;
        let mut away = self.away.lock().lock_or_die("persistent_store.away");
        put(away.get_mut(id).and_then(|a| a.chunk.as_mut()), record);
        Ok(true)
    }

    fn forget_unreadable(&self, named: &Named) -> Result<Forgot, ChunkError> {
        let id = &named.chunk_id;
        let _changing = self.one_at_a_time(id);
        if let Some((index, set)) = named.part {
            if !self.away_sets(id, index).contains(&(index, set)) {
                return Ok(Forgot::ThereAgain);
            }
            self.meta.remove_fragments(id, &[(index, set)])?;
            self.forget_away(id, &[(index, set)]);
            return Ok(Forgot::Yes);
        }
        {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            let chunk = away.get(id).and_then(|a| a.chunk.as_ref());
            let same = |c: &&ChunkEntry| lengths(&c.record, &named.extents).is_some();
            let Some(chunk) = chunk.filter(same) else {
                return Ok(Forgot::ThereAgain);
            };
            if !chunk.record.retention_holds.is_empty() {
                return Ok(Forgot::Held);
            }
        }
        self.meta.remove_chunk(id)?;
        self.replaced_away_chunk(id);
        Ok(Forgot::Yes)
    }

    /// From now on the store does not have this copy or fragment, as if its device were
    /// gone, so that it is stored again from another node. The record stays until then.
    fn is_not_readable(&self, named: &Named) {
        let id = named.chunk_id;
        let _changing = self.one_at_a_time(&id);
        if !matches!(self.find(named), Found::Here(..)) {
            return;
        }
        if let Some((index, set)) = named.part {
            let fragments = self.fragments.lock();
            let mut fragments = fragments.lock_or_die("persistent_store.fragments");
            let sets = fragments.get_mut(&(id, index));
            let it = sets.and_then(|sets| {
                let at = sets.iter().position(|f| f.auth_tag == set)?;
                Some(sets.swap_remove(at))
            });
            drop(fragments);
            // Otherwise it was not served before either.
            let Some(it) = it else {
                return;
            };
            let mut away = self.away.lock().lock_or_die("persistent_store.away");
            let of_chunk: &mut Away = away.entry(id).or_default();
            of_chunk.fragments.push(it);
            drop(away);
            self.forget_segment(&(id, Some(index)));
        } else {
            let entry = {
                let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
                chunks.remove(&id)
            };
            // Otherwise it was not served before either.
            let Some(entry) = entry else {
                return;
            };
            // It is added again when the chunk is stored again.
            if let Some(mut p) = self.pools.get_mut(entry.record.pool_name.as_str()) {
                p.used_bytes = p.used_bytes.saturating_sub(entry.record.data_bytes);
            }
            let mut away = self.away.lock().lock_or_die("persistent_store.away");
            away.entry(id).or_default().chunk = Some(entry);
            drop(away);
            self.forget_segment(&(id, None));
        }
        tracing::error!(
            chunk_id = %id,
            "a device that is emptied does not give this chunk's bytes: it has to be stored \
             again from another node",
        );
    }
}

#[cfg(test)]
pub(super) mod tests;
