#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::atomic::AtomicBool;

use kiseki_block::file::FileBackedDevice;
use kiseki_block::{BlockError, DeviceBackend};
use kiseki_common::ids::ChunkId;
use kiseki_crypto::envelope::Envelope;

use crate::store::ChunkOps as _;

use super::super::tests::{
    chunks_on_two_devices, open_devices, part, test_envelope, there, Unsynced,
};
use super::*;

type Store = Arc<RwLock<PersistentChunkStore>>;

/// Tells when its first sync begins, which then takes a while.
pub(in crate::persistent_store) struct Slow {
    pub device: FileBackedDevice,
    pub syncs: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    pub fails: AtomicBool,
    /// Done once, at the first write.
    pub at_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The same, at the first read.
    pub at_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl DeviceBackend for Slow {
    fn sync(&self) -> Result<(), BlockError> {
        let says = self.syncs.lock().unwrap().take();
        if let Some(says) = says {
            says.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if self.fails.load(Ordering::SeqCst) {
            return Err(BlockError::NotInitialized);
        }
        self.device.sync()
    }
    fn alloc(&self, size: u64) -> Result<Extent, AllocError> {
        self.device.alloc(size)
    }
    fn write(&self, at: &Extent, data: &[u8]) -> Result<(), BlockError> {
        let first = self.at_write.lock().unwrap().take();
        if let Some(first) = first {
            first();
        }
        self.device.write(at, data)
    }
    fn read(&self, at: &Extent) -> Result<Vec<u8>, BlockError> {
        let first = self.at_read.lock().unwrap().take();
        if let Some(first) = first {
            first();
        }
        self.device.read(at)
    }
    fn free(&self, at: &Extent) -> Result<(), AllocError> {
        self.device.free(at)
    }
    fn keep_only(&self, extents: &[Extent]) -> kiseki_block::Corrected {
        self.device.keep_only(extents)
    }
    fn capacity(&self) -> (u64, u64) {
        self.device.capacity()
    }
    fn characteristics(&self) -> &kiseki_block::DeviceCharacteristics {
        self.device.characteristics()
    }
    fn device_id(&self) -> [u8; 16] {
        self.device.device_id()
    }
    fn bitmap_bytes(&self) -> Vec<u8> {
        self.device.bitmap_bytes()
    }
}

struct There {
    dir: tempfile::TempDir,
    store: Store,
    devices: Evacuator,
    chunks: Vec<Envelope>,
}

fn shared(store: PersistentChunkStore) -> (Store, Evacuator) {
    let store = Arc::new(RwLock::new(store));
    let fence = Arc::new(ReclaimFence::open_without_holds());
    (Arc::clone(&store), Evacuator::new(store, Some(fence)))
}

/// How many of the fragments that [`with`] stores are there. What is there is right.
fn fragments(store: &Store, chunks: &[Envelope]) -> usize {
    let here = (1u32..).zip(chunks).filter(|(n, chunk)| {
        match store.read().read_fragment(&chunk.chunk_id, *n, None) {
            Ok(read) => {
                assert_eq!(read.ciphertext, [9; 64]);
                true
            }
            Err(ChunkError::NotFound(_)) => false,
            Err(e) => panic!("{e}"),
        }
    });
    here.count()
}

/// Devices of 64 MiB, and on them five chunks of up to 20 MiB, one that shares its lock
/// with the first, and a fragment of each.
fn with(names: &[&str]) -> There {
    let dir = tempfile::tempdir().unwrap();
    for name in names {
        FileBackedDevice::init(&dir.path().join(name), 64 << 20).unwrap();
    }
    let store = open_devices(dir.path(), names);
    let mut chunks = chunks_on_two_devices();
    chunks.push(test_envelope(65));
    for (n, chunk) in (1u32..).zip(&chunks) {
        store.write_chunk(chunk.clone(), "p").unwrap();
        let fragment = part(chunk.chunk_id, vec![9; 64]);
        store.write_fragment(n, fragment, "p").unwrap();
    }
    store.flush().unwrap();
    let (store, devices) = shared(store);
    There {
        dir,
        store,
        devices,
        chunks,
    }
}

impl There {
    /// The next start, with these devices.
    fn restarted(self, names: &[&str]) -> Self {
        let Self {
            dir,
            store,
            devices,
            chunks,
        } = self;
        drop((store, devices));
        let (store, devices) = shared(open_devices(dir.path(), names));
        Self {
            dir,
            store,
            devices,
            chunks,
        }
    }

    fn id(&self, place: usize) -> DeviceId {
        self.devices.devices()[place].place.device_id
    }

    fn emptied(&self, device: &DeviceId) -> Step {
        let mut pass = Pass::default();
        loop {
            match self.devices.step(device, &mut pass).unwrap() {
                Step::Moved(_) => {}
                over => return over,
            }
        }
    }

    fn all_there(&self) {
        let chunks = &self.chunks;
        assert_eq!(there(&self.store.read(), chunks).len(), chunks.len());
        assert_eq!(fragments(&self.store, chunks), chunks.len());
    }

    fn what_is_on(&self, device: &DeviceId) -> Vec<Named> {
        let there = |e: &Extent| self.devices.pool.device_of(e) == *device;
        let mut walk = Walk::default();
        self.devices.records.next(&mut walk, 1000, there).unwrap()
    }
}

/// Other bytes than those that were written, where the device's file has these. Returns what
/// was there.
fn spoil(file: &Path, at: u64) -> [u8; 64] {
    put(file, at, [0xEE; 64])
}

fn put(file: &Path, at: u64, new: [u8; 64]) -> [u8; 64] {
    use std::os::unix::fs::FileExt as _;
    let mut open = std::fs::OpenOptions::new();
    let file = open.read(true).write(true).open(file).unwrap();
    let mut old = [0; 64];
    file.read_exact_at(&mut old, at).unwrap();
    file.write_all_at(&new, at).unwrap();
    old
}

/// Places in a file, and the bytes that belong there.
type Spoilt = Vec<(u64, [u8; 64])>;

impl There {
    /// A chunk and a fragment on the second device cannot be read any more.
    fn spoil_two(&self) -> (Named, Named, Spoilt) {
        let (b, file) = (self.id(1), self.dir.path().join("b"));
        let on_b = self.what_is_on(&b);
        let places = self.devices.devices();
        let (base, bytes) = (places[0].place.bytes, places[1].place.bytes);
        let data = std::fs::metadata(&file).unwrap().len() - bytes;
        let mut fragment = None;
        let mut chunk = None;
        for named in on_b {
            let one = if named.part.is_some() {
                &mut fragment
            } else {
                &mut chunk
            };
            one.get_or_insert(named);
        }
        let (chunk, fragment) = (chunk.unwrap(), fragment.unwrap());
        // Around the header, which says how long it is.
        let at = [&chunk, &fragment].map(|n| data + n.extents[0].offset - base);
        let spoilt = at.map(|at| (at, spoil(&file, at)));
        (chunk, fragment, spoilt.to_vec())
    }

    fn repair(&self, spoilt: Spoilt) {
        for (at, bytes) in spoilt {
            put(&self.dir.path().join("b"), at, bytes);
        }
    }

    fn used(&self, place: usize) -> u64 {
        let shown = self.devices.devices();
        shown[place].usage.as_ref().unwrap().used_bytes
    }
}

/// D3, D4 and D8: a device may be taken out when nothing is on it, and not before.
#[test]
fn a_device_is_emptied_and_taken_out() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let full = there.devices.on_it(&b).unwrap();
    assert!(full.records > 2, "{full:?}");
    let refused = there.devices.may_be_taken_out(&b);
    assert!(matches!(refused, Err(DeviceError::NotEmpty { on_it, .. }) if on_it == full));

    there.devices.begin(&b).unwrap();
    let refused = there.devices.may_be_taken_out(&b).unwrap_err();
    assert!(refused.to_string().contains("Evacuating"), "{refused}");
    let Step::Empty(emptied) = there.emptied(&b) else {
        panic!("everything can be read");
    };
    assert_eq!(there.devices.on_it(&b).unwrap(), OnIt::default());
    // Empty is not enough: that is not on record yet.
    assert!(there.devices.may_be_taken_out(&b).is_err());
    there.devices.finish(&emptied).unwrap();
    there.devices.may_be_taken_out(&b).unwrap();
    there.all_there();
    // It is final.
    let back = there.devices.cancel(&b);
    assert!(matches!(back, Err(DeviceError::Order { .. })), "{back:?}");
    assert!(there.devices.begin(&b).is_err());

    // The path is still in the list, and then the disk is gone.
    let there = there.restarted(&["a", "b"]);
    there.all_there();
    std::fs::remove_file(there.dir.path().join("b")).unwrap();
    let there = there.restarted(&["a"]);
    there.all_there();
    assert!(!there.store.read().lacks_a_device());
    there.devices.may_be_taken_out(&b).unwrap();
}

/// D3: a kill in between. Nothing is stored on the device before the server knows more.
#[test]
fn an_evacuation_goes_on_after_a_restart() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    there.devices.begin(&b).unwrap();
    let step = there.devices.step(&b, &mut Pass::default()).unwrap();
    assert!(matches!(step, Step::Moved(some) if some.records > 0));
    let left = there.devices.on_it(&b).unwrap();

    let there = there.restarted(&["b", "a"]);
    there.all_there();
    for n in 0x80..0x90 {
        there
            .store
            .read()
            .write_chunk(test_envelope(n), "p")
            .unwrap();
    }
    assert_eq!(there.devices.on_it(&b).unwrap(), left, "it takes nothing");
    assert!(matches!(there.emptied(&b), Step::Empty(_)));
    there.all_there();
}

/// D3: cancelled, it is as any other.
#[test]
fn a_device_takes_data_again_after_a_cancel() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    there.devices.begin(&b).unwrap();
    let Step::Empty(emptied) = there.emptied(&b) else {
        panic!("everything can be read");
    };
    there.devices.cancel(&b).unwrap();
    let stopped = there.devices.step(&b, &mut Pass::default());
    assert!(matches!(stopped, Err(DeviceError::Order { .. })));
    for n in 0x80..0x90 {
        there
            .store
            .read()
            .write_chunk(test_envelope(n), "p")
            .unwrap();
    }
    assert!(there.devices.on_it(&b).unwrap().records > 0);
    // What was found then does not hold any more, also if it is emptied again.
    assert!(there.devices.finish(&emptied).is_err());
    there.devices.begin(&b).unwrap();
    assert!(there.devices.finish(&emptied).is_err());
    let there = there.restarted(&["a", "b"]);
    assert_eq!(
        there.devices.devices()[1].place.state,
        PlaceState::Evacuating
    );
    there.all_there();
}

/// D5, step 4: what happens to a record while its bytes are copied is not undone.
#[test]
fn a_change_during_the_copy_is_kept() {
    let mut there = with(&["a", "b"]);
    let b = there.id(1);
    there.devices.begin(&b).unwrap();
    let batch = there.what_is_on(&b);
    let whole = batch.iter().filter(|n| n.part.is_none());
    let whole: Vec<&Named> = whole.collect();
    let [changed, deleted, replaced, ..] = whole[..] else {
        panic!("too few on the device: {whole:?}");
    };
    let fragment = batch.iter().find(|n| n.part.is_some()).unwrap();
    let copy = |named: &Named| {
        let Found::Here(lengths, tier) = there.store.read().find(named) else {
            panic!("it is there");
        };
        let to = there.devices.copy(named, &lengths, tier).unwrap();
        to.unwrap()
    };
    let all = [changed, deleted, replaced, fragment];
    let copies = all.map(copy);

    let count = {
        let mut store = there.store.write();
        store
            .set_retention_hold(&changed.chunk_id, "legal")
            .unwrap();
        store.delete_chunk_force(&deleted.chunk_id).unwrap();
        store.delete_chunk_force(&replaced.chunk_id).unwrap();
        let mut chunks = there.chunks.iter();
        let again = chunks.find(|c| c.chunk_id == replaced.chunk_id).unwrap();
        assert!(store.write_chunk(again.clone(), "p").unwrap());
        let (index, _) = fragment.part.unwrap();
        let again = part(fragment.chunk_id, vec![9; 64]);
        store.write_fragment(index, again, "p").unwrap();
        store.increment_refcount(&changed.chunk_id).unwrap()
    };
    let swapped = all.into_iter().zip(&copies);
    let swapped = swapped.map(|(named, to)| there.store.read().is_at(named, to).unwrap());
    assert_eq!(swapped.collect::<Vec<_>>(), [true, false, false, false]);

    there.chunks.retain(|c| c.chunk_id != deleted.chunk_id);
    let gone: ChunkId = deleted.chunk_id;
    let kept = changed.chunk_id;
    let there = there.restarted(&["a", "b"]);
    let store = there.store.read();
    assert_eq!(super::super::tests::there(&store, &there.chunks).len(), 5);
    assert!(store.refcount(&gone).is_err());
    assert_eq!(store.refcount(&kept).unwrap(), count);
    drop(store);
    let held = there.store.write().reclaim(&kept);
    assert!(matches!(held, Err(ChunkError::RetentionHoldActive(_))));
}

/// D5, step 3: what is not on the other disks yet is not given up on this one.
#[test]
fn a_copy_that_is_not_synced_is_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name| FileBackedDevice::init(&dir.path().join(name), 64 << 20).unwrap();
    let a = Arc::new(Unsynced(file("a"), AtomicBool::new(false)));
    let devices: Vec<Arc<dyn DeviceBackend>> = vec![Arc::clone(&a) as _, Arc::new(file("b"))];
    let devices = devices.into_iter().map(Ok).collect();
    let store = PersistentChunkStore::from_devices(devices, &dir.path().join("meta")).unwrap();
    store.set_sync_per_write(false);
    let chunks: Vec<Envelope> = (1..=8).map(test_envelope).collect();
    for chunk in &chunks {
        store.write_chunk(chunk.clone(), "p").unwrap();
    }
    store.flush().unwrap();
    let (store, devices) = shared(store);
    let b = devices.devices()[1].place.device_id;
    devices.begin(&b).unwrap();
    let (before, used) = (devices.on_it(&b).unwrap(), a.0.capacity().0);

    a.1.store(true, Ordering::SeqCst);
    assert!(devices.step(&b, &mut Pass::default()).is_err());
    assert_eq!(devices.on_it(&b).unwrap(), before);
    assert_eq!(a.0.capacity().0, used, "the copies are given up");

    a.1.store(false, Ordering::SeqCst);
    let mut pass = Pass::default();
    let moved = devices.step(&b, &mut pass).unwrap();
    assert!(
        matches!(moved, Step::Moved(all) if all == before),
        "{moved:?}"
    );
    // Empty is what is empty after a power loss too.
    a.1.store(true, Ordering::SeqCst);
    assert!(devices.step(&b, &mut pass).is_err());
    a.1.store(false, Ordering::SeqCst);
    let over = devices.step(&b, &mut Pass::default()).unwrap();
    assert!(matches!(over, Step::Empty(_)), "{over:?}");
    assert_eq!(there(&store.read(), &chunks).len(), 8);
}

/// D5 and D7: bytes that cannot be read are stored again from another node. Until then the
/// store says that it does not have them, and the device stays.
#[test]
fn what_cannot_be_read_waits_for_another_copy() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let (chunk, fragment, _) = there.spoil_two();
    let (chunk, fragment) = (&chunk, &fragment);
    there.devices.begin(&b).unwrap();
    let Step::Waiting(left) = there.emptied(&b) else {
        panic!("two cannot be read");
    };
    assert_eq!(left.records, 2);
    let of = |named: &Named| {
        let mut chunks = there.chunks.iter();
        chunks.find(|c| c.chunk_id == named.chunk_id).unwrap()
    };
    assert!(there.store.read().refcount(&chunk.chunk_id).is_err());
    let (index, _) = fragment.part.unwrap();
    let sets = there.store.read().fragment_sets(&fragment.chunk_id, index);
    assert_eq!(sets.len(), 0);
    // It is the same the next time.
    assert!(matches!(there.emptied(&b), Step::Waiting(same) if same == left));

    let store = there.store.read();
    assert!(store.write_chunk(of(chunk).clone(), "p").unwrap());
    let again = part(fragment.chunk_id, vec![9; 64]);
    store.write_fragment(index, again, "p").unwrap();
    drop(store);
    assert!(matches!(there.emptied(&b), Step::Empty(_)));
    there.all_there();
}

/// D7: a read that fails is tried again in the next pass, and nothing of it is left behind.
#[test]
fn what_can_be_read_again_is_served_and_moved() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let (_, _, spoilt) = there.spoil_two();
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(two) if two.records == 2));
    let served = || {
        let store = there.store.read();
        let whole = super::super::tests::there(&store, &there.chunks).len();
        drop(store);
        (whole, fragments(&there.store, &there.chunks))
    };
    assert_eq!(served(), (5, 5));
    there.repair(spoilt);
    assert!(matches!(there.emptied(&b), Step::Empty(_)));
    there.all_there();
}

/// D3: a device that takes data again has all that it had, also what could not be read.
#[test]
fn a_cancel_brings_back_what_could_not_be_read() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let (chunk, fragment, spoilt) = there.spoil_two();
    let pool = |s: &There| s.store.read().pools.get("p").map(|p| p.used_bytes);
    let before = pool(&there);
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(_)));
    there.repair(spoilt);
    there.devices.cancel(&b).unwrap();
    there.devices.serve_what_can_be_read();
    there.all_there();
    assert_eq!(pool(&there), before);
    for named in [chunk, fragment] {
        assert!(matches!(there.store.read().find(&named), Found::Here(..)));
    }
}

/// A copy that nobody can read is no copy: whoever writes the same is not told that it is there.
#[test]
fn a_cancel_does_not_serve_what_cannot_be_read() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let (chunk, fragment, _) = there.spoil_two();
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(_)));
    there.devices.cancel(&b).unwrap();
    there.devices.serve_what_can_be_read();
    let of = |id| there.chunks.iter().find(|c| c.chunk_id == id).unwrap();
    {
        let store = there.store.read();
        store.increment_refcount(&chunk.chunk_id).unwrap_err();
        assert!(store.write_chunk(of(chunk.chunk_id).clone(), "p").unwrap());
        let (index, _) = fragment.part.unwrap();
        let again = part(fragment.chunk_id, vec![9; 64]);
        store.write_fragment(index, again, "p").unwrap();
    }
    there.all_there();
}

/// What was stored again elsewhere takes no space on a device that stays.
#[test]
fn the_space_of_what_was_stored_again_is_free() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let (chunk, fragment, _) = there.spoil_two();
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(_)));
    let store = there.store.read();
    let of = |id| there.chunks.iter().find(|c| c.chunk_id == id).unwrap();
    store.increment_refcount(&chunk.chunk_id).unwrap_err();
    assert!(store.write_chunk(of(chunk.chunk_id).clone(), "p").unwrap());
    // Whoever has it already still has it.
    assert_eq!(store.refcount(&chunk.chunk_id).unwrap(), 2);
    let (index, _) = fragment.part.unwrap();
    let again = part(fragment.chunk_id, vec![9; 64]);
    store.write_fragment(index, again, "p").unwrap();
    store.flush().unwrap();
    drop(store);
    assert_eq!(there.used(1), 0);
    there.all_there();
}

/// A node without a log counts for itself, also what it cannot read.
#[test]
fn what_nothing_counts_any_more_is_dropped() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let (chunk, fragment, _) = there.spoil_two();
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(_)));
    let mut store = there.store.write();
    assert_eq!(store.decrement_refcount(&chunk.chunk_id).unwrap(), 0);
    assert!(store.decrement_refcount(&chunk.chunk_id).is_err());
    store.set_retention_hold(&chunk.chunk_id, "h").unwrap();
    assert_eq!(store.gc(), 0, "it is held");
    store.release_retention_hold(&chunk.chunk_id, "h").unwrap();
    assert_eq!(store.gc_fenced(&|_| false), 0, "another chunk is");
    assert_eq!(store.gc(), 1);
    let (index, _) = fragment.part.unwrap();
    assert!(store.delete_fragment(&fragment.chunk_id, index).unwrap());
    store.flush().unwrap();
    drop(store);
    assert!(matches!(there.emptied(&b), Step::Empty(_)));
    assert_eq!(there.used(1), 0);
}

/// D3: an evacuation that begins again begins from the start.
#[test]
fn a_pass_does_not_go_on_in_another_evacuation() {
    let there = with(&["a", "b"]);
    let (b, mut pass) = (there.id(1), Pass::default());
    there.devices.begin(&b).unwrap();
    while matches!(there.devices.step(&b, &mut pass), Ok(Step::Moved(_))) {}
    there.devices.cancel(&b).unwrap();
    for n in 0x80..0x90 {
        let chunk = test_envelope(n);
        there.store.read().write_chunk(chunk, "p").unwrap();
    }
    assert!(there.devices.on_it(&b).unwrap().records > 0);
    there.devices.begin(&b).unwrap();
    let over = loop {
        match there.devices.step(&b, &mut pass).unwrap() {
            Step::Moved(_) => {}
            over => break over,
        }
    };
    assert!(matches!(over, Step::Empty(_)), "{over:?}");
}

/// D5: a device that takes data again is synced with the others, whenever that is.
#[test]
fn a_device_that_is_cancelled_while_it_is_set_apart_is_synced() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name| FileBackedDevice::init(&dir.path().join(name), 64 << 20).unwrap();
    let (says, hears) = std::sync::mpsc::channel();
    let b = Arc::new(Slow {
        device: file("b"),
        syncs: Mutex::new(Some(says)),
        fails: AtomicBool::new(false),
        at_write: Mutex::default(),
        at_read: Mutex::default(),
    });
    let devices: Vec<Arc<dyn DeviceBackend>> = vec![Arc::new(file("a")), Arc::clone(&b) as _];
    let devices = devices.into_iter().map(Ok).collect();
    let store = PersistentChunkStore::from_devices(devices, &dir.path().join("meta")).unwrap();
    let (store, devices) = shared(store);
    let id = devices.devices()[1].place.device_id;
    devices.begin(&id).unwrap();
    std::thread::scope(|scope| {
        let step = scope.spawn(|| devices.step(&id, &mut Pass::default()).map(drop));
        hears.recv().unwrap();
        devices.cancel(&id).unwrap();
        let _ = step.join().unwrap();
    });
    b.fails.store(true, Ordering::SeqCst);
    assert!(store.read().flush().is_err());
}

/// D5, step 3: somebody else's flush can be told that the copies are not on the disk.
#[test]
fn a_failure_that_another_flush_was_told_of_is_ours_too() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name| FileBackedDevice::init(&dir.path().join(name), 64 << 20).unwrap();
    let a = Arc::new(Slow {
        device: file("a"),
        syncs: Mutex::default(),
        fails: AtomicBool::new(false),
        at_write: Mutex::default(),
        at_read: Mutex::default(),
    });
    let devices: Vec<Arc<dyn DeviceBackend>> = vec![Arc::clone(&a) as _, Arc::new(file("b"))];
    let devices = devices.into_iter().map(Ok).collect();
    let store = PersistentChunkStore::from_devices(devices, &dir.path().join("meta")).unwrap();
    for n in 1..=8 {
        store.write_chunk(test_envelope(n), "p").unwrap();
    }
    let (_, devices) = shared(store);
    let b = devices.devices()[1].place.device_id;
    devices.begin(&b).unwrap();
    let before = devices.on_it(&b).unwrap();
    let (pool, fails) = (Arc::clone(&devices.pool), Arc::clone(&a));
    *a.at_write.lock().unwrap() = Some(Box::new(move || {
        fails.fails.store(true, Ordering::SeqCst);
        assert!(pool.sync().is_err());
        fails.fails.store(false, Ordering::SeqCst);
    }));
    assert!(devices.step(&b, &mut Pass::default()).is_err());
    assert_eq!(devices.on_it(&b).unwrap(), before);
    assert!(
        matches!(devices.step(&b, &mut Pass::default()), Ok(Step::Moved(all)) if all == before)
    );
}

/// D5: who works with the store when a device is closed, or opened again, is waited for.
#[test]
fn who_works_with_the_store_is_waited_for() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    there.devices.begin(&b).unwrap();
    let after = |what: &dyn Fn()| {
        let done = AtomicBool::new(false);
        let (says, hears) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _reading = there.store.read();
                says.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_secs(1));
                done.store(true, Ordering::SeqCst);
            });
            hears.recv().unwrap();
            what();
            assert!(done.load(Ordering::SeqCst));
        });
    };
    // Not the whole step: that can take as long as the other thread sleeps.
    after(&|| {
        there.devices.go_on(&b, &mut Pass::default()).unwrap();
    });
    after(&|| there.devices.cancel(&b).unwrap());
}

/// D5: what was copied in one evacuation is not taken over in the next one.
#[test]
fn a_copy_of_another_evacuation_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name| FileBackedDevice::init(&dir.path().join(name), 64 << 20).unwrap();
    let a = Arc::new(Slow {
        device: file("a"),
        syncs: Mutex::default(),
        fails: AtomicBool::new(false),
        at_write: Mutex::default(),
        at_read: Mutex::default(),
    });
    let devices: Vec<Arc<dyn DeviceBackend>> = vec![Arc::clone(&a) as _, Arc::new(file("b"))];
    let devices = devices.into_iter().map(Ok).collect();
    let store = PersistentChunkStore::from_devices(devices, &dir.path().join("meta")).unwrap();
    for n in 1..=8 {
        store.write_chunk(test_envelope(n), "p").unwrap();
    }
    let (_store, devices) = shared(store);
    let b = devices.devices()[1].place.device_id;
    devices.begin(&b).unwrap();
    let before = devices.on_it(&b).unwrap();
    assert_ne!(before, OnIt::default());
    std::thread::scope(|scope| {
        let (says, hears) = std::sync::mpsc::channel();
        let (goes_on, waits) = std::sync::mpsc::channel::<()>();
        *a.at_write.lock().unwrap() = Some(Box::new(move || {
            says.send(()).unwrap();
            waits.recv().unwrap();
        }));
        let step = scope.spawn(|| devices.step(&b, &mut Pass::default()).map(drop));
        hears.recv().unwrap();
        devices.cancel(&b).unwrap();
        devices.begin(&b).unwrap();
        goes_on.send(()).unwrap();
        let _ = step.join().unwrap();
    });
    assert_eq!(devices.on_it(&b).unwrap(), before);
}

/// D5: another write's bytes have a checksum that is right.
#[test]
fn bytes_of_another_length_are_not_those_of_the_record() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let on_b = there.what_is_on(&b);
    let named = on_b.iter().find(|n| n.part.is_none()).unwrap();
    let written = there.devices.pool.write(&named.extents[0], &[7; 10]);
    written.unwrap();
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(one) if one.records == 1));
}

/// D7: also when the whole device is gone. Nothing is given up with it.
#[test]
fn a_device_that_is_gone_is_empty_when_all_is_stored_again() {
    let there = with(&["a", "b", "c"]);
    let b = there.id(1);
    let gone = there.devices.on_it(&b).unwrap();
    let there = there.restarted(&["a", "!b", "c"]);
    let chunks = there.chunks.clone();
    let here = super::super::tests::there(&there.store.read(), &chunks);
    assert!(here.len() < chunks.len());
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(left) if left == gone));

    for (n, chunk) in (1u32..).zip(&chunks) {
        let store = there.store.read();
        if !here.contains(&chunk.chunk_id.0[0]) {
            assert!(store.write_chunk(chunk.clone(), "p").unwrap());
        }
        if store.fragment_sets(&chunk.chunk_id, n).is_empty() {
            let again = part(chunk.chunk_id, vec![9; 64]);
            store.write_fragment(n, again, "p").unwrap();
        }
    }
    let Step::Empty(emptied) = there.emptied(&b) else {
        panic!("all was stored again");
    };
    there.devices.finish(&emptied).unwrap();
    there.all_there();
    // The other two are emptied into one, what is left of a chunk included.
    let there = there.restarted(&["a", "c"]);
    assert!(!there.store.read().lacks_a_device());
    there.all_there();
}

/// I-C2b: under a hold that is anywhere in the cluster nothing is dropped, neither a copy nor
/// a fragment.
#[test]
fn nothing_is_forgotten_while_the_fence_is_closed() {
    let mut there = with(&["a", "b"]);
    let fence = Arc::new(ReclaimFence::open_without_holds());
    there.devices = Evacuator::new(Arc::clone(&there.store), Some(Arc::clone(&fence)));
    let b = there.id(1);
    let _ = there.spoil_two();
    there.devices.begin(&b).unwrap();
    assert!(matches!(there.emptied(&b), Step::Waiting(_)));
    let left = there.devices.left(&b, &mut Pass::default()).unwrap();
    assert_eq!(left.len(), 2);
    let forget = || left.iter().map(|one| there.devices.forget(one).unwrap());
    fence.set_held(1);
    assert_eq!(forget().collect::<Vec<_>>(), [Forgot::Held; 2]);
    assert_eq!(there.devices.on_it(&b).unwrap().records, 2);
    fence.set_held(0);
    fence.set_caught_up(false);
    assert_eq!(forget().collect::<Vec<_>>(), [Forgot::Held; 2]);
    fence.set_caught_up(true);
    assert_eq!(forget().collect::<Vec<_>>(), [Forgot::Yes; 2]);
    assert!(matches!(there.emptied(&b), Step::Empty(_)));
}

/// D7: what the cluster does not need any more is dropped, but not under a hold, and not
/// what can be read.
#[test]
fn what_is_not_needed_any_more_is_forgotten() {
    let there = with(&["a", "b"]);
    let (b, of_two) = (there.id(1), there.chunks[0].chunk_id);
    let on_b = there.what_is_on(&b);
    assert!(on_b
        .iter()
        .any(|n| n.part.is_none() && n.chunk_id == of_two));
    let mut whole = on_b
        .iter()
        .filter(|n| n.part.is_none() && n.chunk_id != of_two);
    let held = whole.next().unwrap().chunk_id;
    let set = there.store.write().set_retention_hold(&held, "h");
    set.unwrap();
    let there = there.restarted(&["a", "!b"]);
    let used = |s: &There| s.devices.devices()[0].usage.as_ref().unwrap().used_bytes;
    there.devices.begin(&b).unwrap();
    let Step::Waiting(waits) = there.emptied(&b) else {
        panic!("the device is gone");
    };
    let (mut pass, before) = (Pass::default(), used(&there));
    let left = there.devices.left(&b, &mut pass).unwrap();
    assert_eq!(left.len() as u64, waits.records);
    assert_eq!(there.devices.left(&b, &mut pass).unwrap().len(), 0);
    // One is stored again meanwhile.
    let again = left.iter().find(|l| l.named.part.is_some()).unwrap();
    let (index, _) = again.named.part.unwrap();
    let fragment = part(again.chunk_id(), vec![9; 64]);
    let stored = there.store.read().write_fragment(index, fragment, "p");
    stored.unwrap();
    for one in &left {
        let wanted = if std::ptr::eq(one, again) {
            Forgot::ThereAgain
        } else if one.named.part.is_none() && one.chunk_id() == held {
            Forgot::Held
        } else {
            Forgot::Yes
        };
        assert_eq!(there.devices.forget(one).unwrap(), wanted, "{one:?}");
    }
    // What was on the other device of a chunk that is forgotten is free.
    there.devices.flusher.flush().unwrap();
    assert!(used(&there) + (1 << 20) < before);
    assert!(matches!(there.emptied(&b), Step::Waiting(one) if one.records == 1));
    let there = there.restarted(&["a", "!b"]);
    assert_eq!(there.devices.on_it(&b).unwrap().records, 1);
}

/// D4: a chunk that is not served, because another of its devices is gone, counts too, and
/// what is here of it is moved: it is whole again when that device is back.
#[test]
fn a_part_of_a_chunk_that_is_not_served_is_moved_too() {
    let there = with(&["a", "b", "c"]);
    let of_two = |n: &Named| n.part.is_none() && n.chunk_id == there.chunks[0].chunk_id;
    let on: Vec<usize> = (0..3)
        .filter(|i| there.what_is_on(&there.id(*i)).iter().any(of_two))
        .collect();
    let [one, other] = on[..] else {
        panic!("the first chunk has two parts: {on:?}");
    };
    let names = ["a", "b", "c"];
    let without: Vec<String> = (0..3)
        .map(|i| {
            if i == one {
                format!("!{}", names[i])
            } else {
                names[i].into()
            }
        })
        .collect();
    let without: Vec<&str> = without.iter().map(String::as_str).collect();
    let device = there.id(other);
    let there = there.restarted(&without);
    there.devices.begin(&device).unwrap();
    assert!(matches!(there.emptied(&device), Step::Empty(_)));
    let there = there.restarted(&names);
    there.all_there();
}

/// D6: a twentieth of the devices that stay is free afterwards.
#[test]
fn some_of_the_other_devices_stays_free() {
    let there = with(&["a", "b"]);
    let b = there.id(1);
    let mut chunks = (1u32..).map(|n| {
        let mut id = [0xFF; 32];
        id[..4].copy_from_slice(&n.to_be_bytes());
        Envelope {
            ciphertext: vec![1; 1 << 20],
            chunk_id: ChunkId(id),
            ..test_envelope(0)
        }
    });
    let (needed, free) = loop {
        match there.devices.begin(&b) {
            Ok(()) => there.devices.cancel(&b).unwrap(),
            Err(DeviceError::NoRoom { needed, .. }) => {
                let a = there.devices.devices()[0].usage.clone().unwrap();
                break (needed, a.total_bytes - a.used_bytes);
            }
            Err(e) => panic!("{e}"),
        }
        let chunk = chunks.next().unwrap();
        there.store.read().write_chunk(chunk, "p").unwrap();
    };
    assert!(needed <= free, "{needed} would fit in {free}");
}

/// D6.
#[test]
fn a_device_is_emptied_only_if_the_others_have_room() {
    let there = with(&["a", "b"]);
    let [a, b] = [there.id(0), there.id(1)];
    assert!(matches!(
        there.devices.begin(&[7; 16]),
        Err(DeviceError::Unknown)
    ));
    there.devices.begin(&b).unwrap();
    let busy = there.devices.begin(&a);
    assert!(matches!(busy, Err(DeviceError::Busy(other)) if other == b));
    there.devices.cancel(&b).unwrap();
    for n in 0x80..0x84 {
        let large = Envelope {
            ciphertext: vec![n; 12 << 20],
            ..test_envelope(n)
        };
        there.store.read().write_chunk(large, "p").unwrap();
    }
    let full = there.devices.begin(&b);
    assert!(matches!(full, Err(DeviceError::NoRoom { .. })), "{full:?}");
    assert_eq!(there.devices.devices()[1].place.state, PlaceState::Healthy);

    let one = with(&["a"]);
    let last = one.devices.begin(&one.id(0));
    assert!(matches!(last, Err(DeviceError::NoRoom { room: 0, .. })));
}
