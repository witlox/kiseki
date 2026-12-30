//! `DevicePool` — spans N heterogeneous JBOD members into one logical
//! [`DeviceBackend`] (ADR-024: each NVMe/SSD/HDD is an independent pool
//! member; the node presents their combined capacity).
//!
//! A single global address space lets the pool present as one
//! `DeviceBackend` to [`PersistentChunkStore`] without changing the
//! [`Extent`] type or the persisted chunk-meta format. Each device has a
//! [`Place`]: a contiguous slice of the global offset space, after the slices
//! of the places before it. `alloc` picks a device and offsets its local
//! extent into that slice; `read`/`write`/`free` route a global offset back to
//! its device. An extent never spans two (alloc always lands inside one), so
//! routing is a single range lookup.
//!
//! A device keeps its place, whatever order the devices are found in, and its
//! place stays when it is gone: every extent offset that was ever stored
//! depends on it. The store writes the places down and gives them back at the
//! next start.
//!
//! [`PersistentChunkStore`]: ../../kiseki_chunk/persistent_store/struct.PersistentChunkStore.html
//! [`Extent`]: crate::extent::Extent

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use crate::allocator::Corrected;
use crate::backend::{DeviceBackend, DeviceUsage};
use crate::error::{AllocError, BlockError};
use crate::extent::Extent;
use crate::probe::{DeviceCharacteristics, StorageTier};

/// What the store writes down of a device. Its position in the list of them
/// says where its slice begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// [`DeviceBackend::device_id`].
    pub device_id: [u8; 16],
    /// The size of the slice: the device's capacity.
    pub bytes: u64,
    /// What may be done with the device.
    pub state: PlaceState,
}

/// What the store may do with a device (ADR-050 rev 3, D3). The numbers are those of
/// `kiseki_chunk`'s proven transitions, and are written down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PlaceState {
    /// All.
    #[default]
    Healthy = 0,
    /// Nothing new is put there, and what is there is moved.
    Evacuating = 3,
    /// Nothing, for good. Only its place is kept.
    Removed = 4,
}

impl PlaceState {
    /// As it was written down.
    #[must_use]
    pub fn from_code(code: u8) -> Option<Self> {
        let all = [Self::Healthy, Self::Evacuating, Self::Removed];
        all.into_iter().find(|state| *state as u8 == code)
    }
}

/// A device of the pool, as it is now.
#[derive(Clone, Debug)]
pub struct Shown {
    /// Which, and what may be done with it.
    pub place: Place,
    /// What it is, and how much is in use. `None`: it is not there.
    pub usage: Option<DeviceUsage>,
}

struct Member {
    /// As it was at the start. Its state now is `state`.
    place: Place,
    state: AtomicU8,
    /// Whether a sync of the pool leaves the device out.
    apart: AtomicBool,
    base: u64,
    /// `None`: the device is not there.
    device: Option<Arc<dyn DeviceBackend>>,
    /// Cost/performance tier, cached at construction so `alloc` doesn't
    /// re-probe.
    tier: StorageTier,
}

impl Member {
    fn state(&self) -> PlaceState {
        let code = self.state.load(Ordering::Acquire);
        PlaceState::from_code(code).unwrap_or(PlaceState::Removed)
    }

    fn place(&self) -> Place {
        let state = self.state();
        Place {
            state,
            ..self.place
        }
    }

    /// The device, if it is there and something may still be read from it.
    fn device(&self) -> Option<&Arc<dyn DeviceBackend>> {
        let device = self.device.as_ref();
        device.filter(|_| self.state() != PlaceState::Removed)
    }

    /// The device, if it takes data.
    fn healthy(&self) -> Option<&Arc<dyn DeviceBackend>> {
        let device = self.device.as_ref();
        device.filter(|_| self.state() == PlaceState::Healthy)
    }
}

/// Aggregates several [`DeviceBackend`] members behind one backend.
pub struct DevicePool {
    members: Vec<Member>,
    device_id: [u8; 16],
    characteristics: DeviceCharacteristics,
    failed_syncs: AtomicU64,
    /// Whoever syncs has it shared until a failure is counted.
    syncing: RwLock<()>,
    /// The last sync of a device before it was set apart failed, and nobody was told.
    owes_an_error: AtomicBool,
}

impl DevicePool {
    /// A pool of devices that no store has written down, in this order.
    ///
    /// # Errors
    /// As for [`placed`](Self::placed).
    pub fn new(devices: Vec<Arc<dyn DeviceBackend>>) -> Result<Self, BlockError> {
        Self::placed(&[], devices)
    }

    /// A pool in which each device of `known` has the place it had, and the
    /// others come after them.
    ///
    /// # Errors
    /// [`BlockError::NotInitialized`] if there is no device at all, and
    /// [`BlockError::WrongDevices`] if two have the same id, or if one has
    /// another size than when it was written down.
    pub fn placed(
        known: &[Place],
        mut devices: Vec<Arc<dyn DeviceBackend>>,
    ) -> Result<Self, BlockError> {
        let first = devices.first().ok_or(BlockError::NotInitialized)?;
        let (device_id, characteristics) = (first.device_id(), first.characteristics().clone());
        let mut members: Vec<Member> = Vec::with_capacity(known.len().max(devices.len()));
        let mut end = 0u64;
        let mut add = |place: Place, device: Option<Arc<dyn DeviceBackend>>| {
            let medium = device.as_ref().map(|d| d.characteristics().medium);
            members.push(Member {
                place,
                state: AtomicU8::new(place.state as u8),
                apart: AtomicBool::new(false),
                base: end,
                tier: medium.map_or(StorageTier::Cold, StorageTier::of),
                device,
            });
            end = end.saturating_add(place.bytes);
        };
        for place in known {
            let here = devices
                .iter()
                .position(|d| place.device_id == d.device_id());
            let device = here.map(|i| devices.remove(i));
            // It is looked at no more, whatever is on it now.
            let device = device.filter(|_| place.state != PlaceState::Removed);
            if let Some(bytes) = device.as_ref().map(|d| d.capacity().1) {
                if bytes != place.bytes {
                    return Err(BlockError::WrongDevices(format!(
                        "device {} has {bytes} bytes for chunks, and had {}",
                        uuid::Uuid::from_bytes(place.device_id),
                        place.bytes,
                    )));
                }
            }
            add(*place, device);
        }
        for device in devices {
            let place = Place {
                device_id: device.device_id(),
                bytes: device.capacity().1,
                state: PlaceState::Healthy,
            };
            add(place, Some(device));
        }
        let mut ids: Vec<_> = members.iter().map(|m| m.place.device_id).collect();
        ids.sort_unstable();
        if let Some(twice) = ids.windows(2).find(|two| two[0] == two[1]) {
            return Err(BlockError::WrongDevices(format!(
                "two devices have the id {}: one is a copy of the other, or is given twice",
                uuid::Uuid::from_bytes(twice[0]),
            )));
        }
        Ok(Self {
            members,
            device_id,
            characteristics,
            failed_syncs: AtomicU64::new(0),
            syncing: RwLock::new(()),
            owes_an_error: AtomicBool::new(false),
        })
    }

    /// The pool, or its device if that is all there is.
    #[must_use]
    pub fn into_backend(self: Arc<Self>) -> Arc<dyn DeviceBackend> {
        match self.members.as_slice() {
            [Member {
                device: Some(only), ..
            }] => Arc::clone(only),
            _ => self,
        }
    }

    /// From now on this may be done with the device. The store has written it down.
    /// Whoever chose the device for new data before that may still put it there.
    pub fn set_state(&self, device_id: &[u8; 16], state: PlaceState) {
        let Some(member) = self.member(device_id) else {
            return;
        };
        if state == PlaceState::Healthy {
            member.apart.store(false, Ordering::Release);
        }
        member.state.store(state as u8, Ordering::Release);
    }

    /// The device with this id.
    #[must_use]
    pub fn shown(&self, device_id: &[u8; 16]) -> Option<Shown> {
        self.all().find(|s| s.place.device_id == *device_id)
    }

    /// Every device that the store has or had, in the order of the places.
    pub fn all(&self) -> impl Iterator<Item = Shown> + '_ {
        self.members.iter().map(|m| Shown {
            place: m.place(),
            usage: m.device().map(|d| usage(m, d)),
        })
    }

    /// Whose place this is, of what is there or not.
    #[must_use]
    pub fn device_of(&self, extent: &Extent) -> [u8; 16] {
        self.members[self.route(extent.offset).0].place.device_id
    }

    /// Syncs a device on which nothing new is put any more, and leaves it out of the pool's
    /// [`DeviceBackend::sync`] from then on: a disk that takes no writes must not make every
    /// flush of the node fail. If this sync fails, the pool's next one does too, since what
    /// was written just before may be asked to be durable then.
    ///
    /// # Errors
    /// The device's.
    pub fn sync_apart(&self, device_id: &[u8; 16]) -> Result<(), BlockError> {
        let Some(member) = self.member(device_id) else {
            return Ok(());
        };
        // Whoever wrote to it without a record yet has to hear of this one too.
        let _counted = self.syncing.read().unwrap_or_else(PoisonError::into_inner);
        let synced = member.device().map_or(Ok(()), |d| d.sync());
        if synced.is_err() {
            self.failed_syncs.fetch_add(1, Ordering::SeqCst);
            if !member.apart.load(Ordering::Acquire) {
                self.owes_an_error.store(true, Ordering::Release);
            }
        }
        member.apart.store(true, Ordering::Release);
        synced
    }

    fn member(&self, device_id: &[u8; 16]) -> Option<&Member> {
        let of = |m: &&Member| m.place.device_id == *device_id;
        self.members.iter().find(of)
    }

    /// How many syncs of the pool failed. The system reports data that it could not write
    /// once, to whoever asks first, and says after that that all is well. Those that go on now
    /// are waited for, since one of them may have been told already.
    #[must_use]
    pub fn failed_syncs(&self) -> u64 {
        drop(self.syncing.write().unwrap_or_else(PoisonError::into_inner));
        self.failed_syncs.load(Ordering::SeqCst)
    }

    /// For the store to write down, before it allocates anything.
    #[must_use]
    pub fn places(&self) -> Vec<Place> {
        self.members.iter().map(Member::place).collect()
    }

    /// The places whose device is not there and should be.
    #[must_use]
    pub fn away(&self) -> Vec<Place> {
        let should = |m: &&Member| m.state() != PlaceState::Removed;
        let away = self.members.iter().filter(should);
        let away = away.filter(|m| m.device.is_none());
        away.map(Member::place).collect()
    }

    /// Whether the device of this extent is there.
    #[must_use]
    pub fn has(&self, extent: &Extent) -> bool {
        let member = &self.members[self.route(extent.offset).0];
        member.device().is_some()
    }

    /// The devices that are there.
    fn here(&self) -> impl Iterator<Item = &Arc<dyn DeviceBackend>> {
        self.members.iter().filter_map(Member::device)
    }

    /// Number of places, also of those whose device is not there.
    #[must_use]
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Always false — [`placed`](Self::placed) wants a device.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Free bytes on the device at place `i`, none if it takes no data.
    fn member_free(&self, i: usize) -> u64 {
        let capacity = self.members[i].healthy().map(|d| d.capacity());
        capacity.map_or(0, |(used, total)| total.saturating_sub(used))
    }

    /// Try members in `order` until one satisfies the request; translate
    /// the chosen member's local extent into the pool's global address
    /// space.
    fn try_alloc_ordered(&self, size: u64, order: &[usize]) -> Result<Extent, AllocError> {
        let mut last_err = AllocError::DeviceFull {
            requested: size,
            available: 0,
        };
        for &i in order {
            let Some(device) = self.members[i].healthy() else {
                continue;
            };
            match device.alloc(size) {
                Ok(local) => {
                    let offset = self.members[i].base + local.offset;
                    return Ok(Extent::new(offset, local.length));
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// Map a global offset to `(place, local_offset)`.
    fn route(&self, global_offset: u64) -> (usize, u64) {
        // The last one that begins at or before the offset. N is small (≤ 16).
        let begins = |m: &Member| m.base <= global_offset;
        let i = self.members.iter().rposition(begins).unwrap_or(0);
        (i, global_offset - self.members[i].base)
    }

    /// The extent's device, and where it is there.
    fn local(&self, extent: &Extent) -> Result<(&Arc<dyn DeviceBackend>, Extent), BlockError> {
        let (i, offset) = self.route(extent.offset);
        let device = self.members[i].device().ok_or(BlockError::Away(i))?;
        Ok((device, Extent::new(offset, extent.length)))
    }
}

impl DeviceBackend for DevicePool {
    fn alloc(&self, size: u64) -> Result<Extent, AllocError> {
        // Class-aware default placement (ADR-024): prefer the fastest
        // tier, and within a tier the member with the most free space.
        // Spill to the next-slower tier only when the faster ones can't
        // satisfy the request — so hot data lands on NVMe across a
        // heterogeneous fleet, and the cluster degrades to bulk/cold
        // instead of returning ENOSPC while slower capacity remains.
        let mut order: Vec<usize> = (0..self.members.len()).collect();
        order.sort_by_key(|&i| (self.members[i].tier, std::cmp::Reverse(self.member_free(i))));
        self.try_alloc_ordered(size, &order)
    }

    fn alloc_in_tier(&self, size: u64, tier: Option<StorageTier>) -> Result<Extent, AllocError> {
        // ADR-045 §D4: honor an explicit tier hint — place on the
        // requested tier's members first (most-free), then spill to the
        // remaining tiers in cost order (fast → cold). No hint falls
        // back to the fastest-fit default.
        let Some(want) = tier else {
            return self.alloc(size);
        };
        let mut order: Vec<usize> = (0..self.members.len()).collect();
        order.sort_by_key(|&i| {
            (
                self.members[i].tier != want, // requested tier sorts first
                self.members[i].tier,         // then cost order among the rest
                std::cmp::Reverse(self.member_free(i)),
            )
        });
        self.try_alloc_ordered(size, &order)
    }

    fn write(&self, extent: &Extent, data: &[u8]) -> Result<(), BlockError> {
        let (device, local) = self.local(extent)?;
        device.write(&local, data)
    }

    fn read(&self, extent: &Extent) -> Result<Vec<u8>, BlockError> {
        let (device, local) = self.local(extent)?;
        device.read(&local)
    }

    fn free(&self, extent: &Extent) -> Result<(), AllocError> {
        let (device, local) = self
            .local(extent)
            .map_err(|e| AllocError::Inconsistency(e.to_string()))?;
        device.free(&local)
    }

    fn keep_only(&self, extents: &[Extent]) -> Corrected {
        let mut of_member = vec![Vec::new(); self.members.len()];
        for extent in extents {
            let (i, local) = self.route(extent.offset);
            of_member[i].push(Extent::new(local, extent.length));
        }
        let mut corrected = Corrected::default();
        for (member, extents) in self.members.iter().zip(&of_member) {
            if let Some(device) = member.device() {
                let of_device = device.keep_only(extents);
                corrected.taken += of_device.taken;
                corrected.freed += of_device.freed;
            }
        }
        corrected
    }

    fn sync(&self) -> Result<(), BlockError> {
        // Sync every member; surface the first error after attempting
        // all so a single bad device can't leave others unflushed.
        let _counted = self.syncing.read().unwrap_or_else(PoisonError::into_inner);
        let mut first_err = None;
        let with_us = |m: &&Member| !m.apart.load(Ordering::Acquire);
        let members = self.members.iter().filter(with_us);
        for device in members.filter_map(Member::device) {
            if let Err(e) = device.sync() {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if self.owes_an_error.swap(false, Ordering::AcqRel) {
            let last = "a device failed when it was synced for the last time";
            first_err = first_err.or(Some(std::io::Error::other(last).into()));
        }
        first_err.map_or(Ok(()), |e| {
            self.failed_syncs.fetch_add(1, Ordering::SeqCst);
            Err(e)
        })
    }

    fn capacity(&self) -> (u64, u64) {
        let here = self.members.iter();
        let here = here.filter_map(|m| Some((m, m.device()?)));
        let of_devices = here.map(|(m, d)| usage(m, d));
        let of_devices = of_devices.map(|u| (u.used_bytes, u.total_bytes));
        of_devices.fold((0, 0), |(used, total), of| (used + of.0, total + of.1))
    }

    fn characteristics(&self) -> &DeviceCharacteristics {
        &self.characteristics
    }

    fn device_id(&self) -> [u8; 16] {
        self.device_id
    }

    fn bitmap_bytes(&self) -> Vec<u8> {
        // Concatenate member bitmaps — used by scrub/debug, not on the
        // hot path.
        let mut out = Vec::new();
        for device in self.here() {
            out.extend_from_slice(&device.bitmap_bytes());
        }
        out
    }

    fn taken_by(&self, extents: &[Extent]) -> Vec<u64> {
        let mut of_member = vec![Vec::new(); self.members.len()];
        for extent in extents {
            let (i, offset) = self.route(extent.offset);
            of_member[i].push(Extent::new(offset, extent.length));
        }
        let members = self.members.iter().zip(&of_member);
        let here = members.filter_map(|(m, extents)| Some(m.device()?.taken_by(extents)));
        here.flatten().collect()
    }

    fn device_breakdown(&self) -> Vec<DeviceUsage> {
        // One entry per member (heterogeneous JBOD).
        let here = self.members.iter();
        let here = here.filter_map(|m| Some((m, m.device()?)));
        here.map(|(m, d)| usage(m, d)).collect()
    }
}

/// One that is emptied has no room: nobody can put anything there (D10).
fn usage(member: &Member, device: &Arc<dyn DeviceBackend>) -> DeviceUsage {
    let (used_bytes, total_bytes) = device.capacity();
    let takes_data = member.state() == PlaceState::Healthy;
    DeviceUsage {
        device_id: member.place.device_id,
        medium: device.characteristics().medium,
        used_bytes,
        total_bytes: if takes_data { total_bytes } else { used_bytes },
        takes_data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::FileBackedDevice;
    use tempfile::tempdir;

    const MB: u64 = 1024 * 1024;

    fn member(dir: &std::path::Path, name: &str, size: u64) -> Arc<dyn DeviceBackend> {
        Arc::new(FileBackedDevice::init(&dir.join(name), size).unwrap())
    }

    #[test]
    fn each_device_keeps_its_own_extents() {
        let dir = tempdir().unwrap();
        let members = || {
            let names = ["a.dev", "b.dev"];
            names.map(|n| Arc::new(FileBackedDevice::open(&dir.path().join(n)).unwrap()) as _)
        };
        member(dir.path(), "a.dev", 32 * MB);
        member(dir.path(), "b.dev", 32 * MB);
        let there: Vec<Extent> = {
            let pool = DevicePool::new(members().into()).unwrap();
            // A full pool has extents on both.
            std::iter::from_fn(|| pool.alloc(8 * MB).ok()).collect()
        };
        let pool = DevicePool::new(members().into()).unwrap();
        assert_eq!(pool.capacity().0, 0, "the map was not synced");
        pool.keep_only(&there);
        let bytes: u64 = there.iter().map(|e| e.length).sum();
        assert_eq!(pool.capacity().0, bytes);
        assert!(pool.alloc(8 * MB).is_err());
    }

    #[test]
    fn what_extents_take_is_told_for_each_device_that_is_there() {
        let dir = tempdir().unwrap();
        let [a, b] = ["a.dev", "b.dev"].map(|name| member(dir.path(), name, 32 * MB));
        let pool = DevicePool::new(vec![a, Arc::clone(&b)]).unwrap();
        let all: Vec<Extent> = std::iter::from_fn(|| pool.alloc(4 * MB).ok()).collect();
        let on_b = |e: &&Extent| pool.route(e.offset).0 == 1;
        let some: Vec<Extent> = all.iter().copied().take(3).collect();
        let bytes = |on: bool| -> u64 {
            let there = some.iter().filter(|e| on_b(e) == on);
            there.map(|e| e.length).sum()
        };
        assert!(bytes(true) > 0 && bytes(false) > 0, "both have some");
        assert_eq!(pool.taken_by(&some), [bytes(false), bytes(true)]);

        let without_a = DevicePool::placed(&pool.places(), vec![b]).unwrap();
        assert_eq!(without_a.taken_by(&some), [bytes(true)]);
        assert_eq!(without_a.device_breakdown().len(), 1);
    }

    /// ADR-050 rev 3, D3, D5 and D10. Two devices: one with a chunk is emptied, stops being
    /// emptied, is emptied again and is given up.
    #[test]
    fn a_device_that_is_emptied_takes_nothing_and_is_read() {
        let dir = tempdir().unwrap();
        let [a, b] = ["a.dev", "b.dev"].map(|name| member(dir.path(), name, 32 * MB));
        let of_b = b.device_id();
        let pool = DevicePool::new(vec![Arc::clone(&a), Arc::clone(&b)]).unwrap();
        let first = std::iter::from_fn(|| pool.alloc(4096).ok());
        let stored = first.take(8).find(|e| pool.device_of(e) == of_b);
        let stored = stored.expect("the devices take turns");
        pool.write(&stored, b"chunk").unwrap();
        let ((_, all), used) = (pool.capacity(), b.capacity().0);

        pool.set_state(&of_b, PlaceState::Evacuating);
        let some: Vec<Extent> = (0..8).map(|_| pool.alloc(4096).unwrap()).collect();
        assert!(some.iter().all(|e| pool.device_of(e) != of_b));
        assert_eq!(pool.read(&stored).unwrap(), b"chunk");
        assert_eq!(pool.capacity().1, all - (b.capacity().1 - used));
        assert!(!pool.shown(&of_b).unwrap().usage.unwrap().takes_data);

        pool.set_state(&of_b, PlaceState::Healthy);
        assert_eq!(pool.capacity().1, all);
        let more = (0..8).map(|_| pool.alloc(4096).unwrap());
        assert!(more.into_iter().any(|e| pool.device_of(&e) == of_b));

        for state in [PlaceState::Evacuating, PlaceState::Removed] {
            pool.set_state(&of_b, state);
        }
        // Also at the next start, although the device is given again.
        let next = DevicePool::placed(&pool.places(), vec![a, b]).unwrap();
        for pool in [pool, next] {
            assert!(!pool.has(&stored));
            assert!(matches!(pool.read(&stored), Err(BlockError::Away(1))));
            assert!(pool.away().is_empty(), "it is not missed");
            assert_eq!(pool.device_breakdown().len(), 1);
            assert!(pool.shown(&of_b).unwrap().usage.is_none());
        }
    }

    /// A device with another sync.
    struct Syncs<F>(Arc<dyn DeviceBackend>, F);
    impl<F: Fn() -> Result<(), BlockError> + Send + Sync> DeviceBackend for Syncs<F> {
        fn sync(&self) -> Result<(), BlockError> {
            (self.1)()
        }
        fn alloc(&self, size: u64) -> Result<Extent, AllocError> {
            self.0.alloc(size)
        }
        fn write(&self, e: &Extent, d: &[u8]) -> Result<(), BlockError> {
            self.0.write(e, d)
        }
        fn read(&self, e: &Extent) -> Result<Vec<u8>, BlockError> {
            self.0.read(e)
        }
        fn free(&self, e: &Extent) -> Result<(), AllocError> {
            self.0.free(e)
        }
        fn keep_only(&self, e: &[Extent]) -> Corrected {
            self.0.keep_only(e)
        }
        fn capacity(&self) -> (u64, u64) {
            self.0.capacity()
        }
        fn characteristics(&self) -> &DeviceCharacteristics {
            self.0.characteristics()
        }
        fn device_id(&self) -> [u8; 16] {
            self.0.device_id()
        }
        fn bitmap_bytes(&self) -> Vec<u8> {
            self.0.bitmap_bytes()
        }
    }

    /// D5: a disk that fails and is emptied does not make every flush of the node fail.
    #[test]
    fn a_device_that_is_emptied_is_synced_by_itself() {
        let dir = tempdir().unwrap();
        let [a, b] = ["a.dev", "b.dev"].map(|name| member(dir.path(), name, 8 * MB));
        let of_b = b.device_id();
        let pool = DevicePool::new(vec![
            a,
            Arc::new(Syncs(b, || Err(BlockError::NotInitialized))),
        ])
        .unwrap();
        assert!(pool.sync().is_err());
        assert_eq!(pool.failed_syncs(), 1);
        pool.set_state(&of_b, PlaceState::Evacuating);
        assert!(pool.sync().is_err(), "it may have data of just now");
        let failed = pool.failed_syncs();
        assert!(pool.sync_apart(&of_b).is_err());
        assert_eq!(pool.failed_syncs(), failed + 1);
        assert!(pool.sync().is_err(), "somebody has to be told");
        pool.sync().unwrap();
        assert!(pool.sync_apart(&of_b).is_err());
        pool.sync().unwrap();
        // It takes data again, so it counts again.
        pool.set_state(&of_b, PlaceState::Healthy);
        assert!(pool.sync().is_err());
    }

    /// The system tells one sync only that data could not be written. Until that one has
    /// counted it, nobody may take the number for the last word.
    #[test]
    fn a_failure_that_another_sync_was_told_of_is_counted() {
        let dir = tempdir().unwrap();
        let [a, b] = ["a.dev", "b.dev"].map(|name| member(dir.path(), name, 8 * MB));
        let broken = Syncs(a, || Err(BlockError::NotInitialized));
        let (says, hears) = std::sync::mpsc::sync_channel(0);
        let slow = Syncs(b, move || {
            says.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            Ok(())
        });
        let pool = DevicePool::new(vec![Arc::new(broken), Arc::new(slow)]).unwrap();
        std::thread::scope(|scope| {
            let sync = scope.spawn(|| pool.sync());
            hears.recv().unwrap();
            assert_eq!(pool.failed_syncs(), 1);
            assert!(sync.join().unwrap().is_err());
        });
    }

    #[test]
    fn capacity_is_sum_of_members() {
        let dir = tempdir().unwrap();
        let pool = DevicePool::new(vec![
            member(dir.path(), "a.dev", 64 * MB),
            member(dir.path(), "b.dev", 32 * MB),
            member(dir.path(), "c.dev", 16 * MB),
        ])
        .unwrap();
        let (_used, total) = pool.capacity();
        // Sum of the three members' data-region totals.
        let expected: u64 = [64 * MB, 32 * MB, 16 * MB]
            .iter()
            .map(|&s| {
                FileBackedDevice::init(&dir.path().join(format!("probe-{s}")), s)
                    .unwrap()
                    .capacity()
                    .1
            })
            .sum();
        assert_eq!(total, expected);
        assert_eq!(pool.len(), 3);
    }

    #[test]
    fn write_read_roundtrip_across_members() {
        let dir = tempdir().unwrap();
        let pool = DevicePool::new(vec![
            member(dir.path(), "a.dev", 8 * MB),
            member(dir.path(), "b.dev", 8 * MB),
            member(dir.path(), "c.dev", 8 * MB),
        ])
        .unwrap();
        // Enough distinct writes to land on more than one member.
        let mut kept = Vec::new();
        for i in 0..300u32 {
            let payload = format!("pool payload {i} ----------------------------------------");
            let ext = pool.alloc(payload.len() as u64).unwrap();
            pool.write(&ext, payload.as_bytes()).unwrap();
            kept.push((ext, payload));
        }
        for (ext, expected) in &kept {
            assert_eq!(pool.read(ext).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn routing_hits_distinct_members() {
        let dir = tempdir().unwrap();
        let pool = DevicePool::new(vec![
            member(dir.path(), "a.dev", 8 * MB),
            member(dir.path(), "b.dev", 8 * MB),
        ])
        .unwrap();
        // An offset in member-0's slice routes to 0; an offset past
        // member-0's total routes to 1.
        let m0_total = pool.places()[0].bytes;
        assert_eq!(pool.route(0), (0, 0));
        assert_eq!(pool.route(4096), (0, 4096));
        assert_eq!(pool.route(m0_total), (1, 0));
        assert_eq!(pool.route(m0_total + 4096), (1, 4096));
    }

    #[test]
    fn free_returns_capacity_across_members() {
        let dir = tempdir().unwrap();
        let pool = DevicePool::new(vec![
            member(dir.path(), "a.dev", 8 * MB),
            member(dir.path(), "b.dev", 8 * MB),
        ])
        .unwrap();
        let mut exts = Vec::new();
        for _ in 0..50 {
            exts.push(pool.alloc(8192).unwrap());
        }
        assert!(pool.capacity().0 > 0);
        for e in &exts {
            pool.free(e).unwrap();
        }
        assert_eq!(pool.capacity().0, 0);
    }

    /// I-C7. A corrupt record fails the read that needs it. It does not end the process, and
    /// it does not get the bytes of the next device.
    #[test]
    fn a_place_that_no_device_has_is_an_error() {
        let dir = tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|n| member(dir.path(), n, 32 * MB));
        let pool = DevicePool::new(vec![a, b]).unwrap();
        let stored = pool.alloc(5).unwrap();
        pool.write(&stored, b"bytes").unwrap();
        let of_b = pool.members[1].base;
        for (offset, length) in [
            (u64::MAX, 4096),
            (u64::MAX - 4096, 4096),
            (0, u64::MAX),
            (of_b - 4096, 8192),
            (pool.capacity().1, 4096),
            // No extent is that short or that long.
            (0, 0),
            (0, 7),
            (0, 17 * MB),
        ] {
            let extent = Extent::new(offset, length);
            let read = pool.read(&extent);
            assert!(matches!(read, Err(BlockError::Outside { .. })), "{read:?}");
            let written = pool.write(&extent, b"x");
            assert!(written.is_err(), "{extent:?}");
            pool.keep_only(&[extent, stored]);
            assert_eq!(pool.taken_by(&[extent, stored]).len(), 2);
        }
        assert_eq!(pool.read(&stored).unwrap(), b"bytes");
    }

    /// I-C8. Another size would move every place after it.
    #[test]
    fn a_device_that_is_not_the_one_written_down_is_refused() {
        let dir = tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|n| member(dir.path(), n, 8 * MB));
        let known = DevicePool::new(vec![a.clone(), b.clone()])
            .unwrap()
            .places();
        for bytes in [known[0].bytes - 4096, known[0].bytes + 4096] {
            let other = [Place { bytes, ..known[0] }, known[1]];
            let refused = DevicePool::placed(&other, vec![a.clone(), b.clone()]);
            assert!(matches!(refused.err(), Some(BlockError::WrongDevices(_))));
        }
        for known in [&[][..], &known] {
            let refused = DevicePool::placed(known, vec![a.clone(), b.clone(), a.clone()]);
            assert!(matches!(refused.err(), Some(BlockError::WrongDevices(_))));
        }
    }

    #[test]
    fn empty_pool_rejected() {
        assert!(DevicePool::new(vec![]).is_err());
    }

    /// Mock that wraps a file-backed device but reports a chosen medium,
    /// so tier-preference routing can be exercised (a real file always
    /// probes as `Bulk`).
    struct TierMock {
        inner: FileBackedDevice,
        chars: crate::probe::DeviceCharacteristics,
    }

    impl TierMock {
        fn new(path: &std::path::Path, size: u64, medium: crate::probe::DetectedMedium) -> Self {
            let inner = FileBackedDevice::init(path, size).unwrap();
            let mut chars = crate::probe::DeviceCharacteristics::file_backed_defaults();
            chars.medium = medium;
            Self { inner, chars }
        }
    }

    impl DeviceBackend for TierMock {
        fn alloc(&self, size: u64) -> Result<Extent, AllocError> {
            self.inner.alloc(size)
        }
        fn write(&self, e: &Extent, d: &[u8]) -> Result<(), BlockError> {
            self.inner.write(e, d)
        }
        fn read(&self, e: &Extent) -> Result<Vec<u8>, BlockError> {
            self.inner.read(e)
        }
        fn free(&self, e: &Extent) -> Result<(), AllocError> {
            self.inner.free(e)
        }
        fn keep_only(&self, e: &[Extent]) -> Corrected {
            self.inner.keep_only(e)
        }
        fn sync(&self) -> Result<(), BlockError> {
            self.inner.sync()
        }
        fn capacity(&self) -> (u64, u64) {
            self.inner.capacity()
        }
        fn characteristics(&self) -> &crate::probe::DeviceCharacteristics {
            &self.chars
        }
        fn device_id(&self) -> [u8; 16] {
            self.inner.device_id()
        }
        fn bitmap_bytes(&self) -> Vec<u8> {
            self.inner.bitmap_bytes()
        }
    }

    #[test]
    fn alloc_in_tier_prefers_requested_class_then_spills() {
        use crate::probe::{DetectedMedium, StorageTier};
        let dir = tempdir().unwrap();
        // member 0 = fast (NVMe), member 1 = cold (HDD).
        let fast: Arc<dyn DeviceBackend> = Arc::new(TierMock::new(
            &dir.path().join("fast"),
            8 * MB,
            DetectedMedium::NvmeSsd,
        ));
        let cold: Arc<dyn DeviceBackend> = Arc::new(TierMock::new(
            &dir.path().join("cold"),
            8 * MB,
            DetectedMedium::Hdd,
        ));
        let pool = DevicePool::new(vec![fast, cold]).unwrap();
        let fast_total = pool.places()[0].bytes; // member-0 slice = [0, fast_total)

        // Cold hint → lands on the cold member (global offset past member-0).
        let c = pool.alloc_in_tier(4096, Some(StorageTier::Cold)).unwrap();
        assert!(
            c.offset >= fast_total,
            "Cold hint must land on the cold member"
        );

        // Fast hint → lands on the fast member.
        let f = pool.alloc_in_tier(4096, Some(StorageTier::Fast)).unwrap();
        assert!(
            f.offset < fast_total,
            "Fast hint must land on the fast member"
        );

        // No hint → fastest-fit default (fast member).
        let n = pool.alloc_in_tier(4096, None).unwrap();
        assert!(n.offset < fast_total, "no hint defaults to fastest tier");
    }
}
