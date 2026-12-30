#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kiseki_block::file::FileBackedDevice;
use kiseki_block::{DeviceBackend, DevicePool};
use kiseki_common::tenancy::KeyEpoch;

use super::super::evacuate::tests::Slow;
use super::super::tests::{as_the_server_runs_it, killed, open_devices, test_envelope};
use super::*;
use crate::store::StoredSet;

const ID: ChunkId = ChunkId([7; 32]);

/// Fragment 2 of the chunk, or a copy of it, as it is sealed under `epoch`.
fn sealed(epoch: u8) -> Envelope {
    Envelope {
        ciphertext: vec![epoch; 5000],
        auth_tag: [epoch; 16],
        nonce: [epoch; 12],
        system_epoch: KeyEpoch(u64::from(epoch)),
        ..test_envelope(7)
    }
}

fn keep_as(store: &Store, index: u32, part: Envelope, digest: [u8; 32]) -> Result<(), ChunkError> {
    let said = std::cell::Cell::new(0);
    let kept = || {
        assert!(store.try_write().is_none(), "nothing can be freed now");
        said.set(said.get() + 1);
    };
    let done = PersistentChunkStore::keep_durably(store, index, part, "p", digest, &kept);
    assert_eq!(said.get(), i32::from(done.is_ok()));
    done
}

fn keep(store: &Store, index: u32, part: Envelope) -> Result<(), ChunkError> {
    let digest = digest_of(&part.ciphertext);
    keep_as(store, index, part, digest)
}

/// The epochs of what is there. All of it can be read, and is right.
fn epochs(store: &Store, index: u32) -> Vec<u64> {
    let store = store.read();
    let mut sets = store.fragment_sets(&ID, index);
    sets.sort_unstable();
    for s in &sets {
        let read = if index == WHOLE_COPY {
            store.read_chunk(&ID)
        } else {
            store.read_fragment(&ID, index, Some(s.set))
        };
        assert_eq!(read.unwrap(), sealed(u8::try_from(s.epoch).unwrap()));
    }
    sets.iter().map(|s| s.epoch).collect()
}

fn after_a_kill(dir: &Path, name: &str) -> Store {
    let (dev, meta) = killed(dir, name);
    RwLock::new(PersistentChunkStore::open(&dev, &meta).unwrap())
}

fn on_one_device(dir: &Path) -> Store {
    RwLock::new(as_the_server_runs_it(dir))
}

/// What is kept is on the disk when the answer comes, and only then the older one goes.
#[test]
fn a_part_is_on_the_disk_before_the_older_one_goes() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_one_device(dir.path());
    store.read().write_fragment(2, sealed(1), "p").unwrap();
    store.read().flush().unwrap();
    let kept = sealed(3).auth_tag;
    assert!(
        !store.write().drop_older(&ID, 2, kept, 1).unwrap(),
        "nothing new"
    );
    // As a client writes it.
    store.read().write_fragment(2, sealed(3), "p").unwrap();
    assert!(
        !store.write().drop_older(&ID, 2, kept, 1).unwrap(),
        "in memory"
    );
    assert_eq!(epochs(&store, 2), [1, 3]);
    keep(&store, 2, sealed(3)).unwrap();
    assert_eq!(epochs(&after_a_kill(dir.path(), "kept"), 2), [1, 3]);

    // Whoever writes it again has it in memory only.
    store.read().write_fragment(2, sealed(3), "p").unwrap();
    assert!(!store.write().drop_older(&ID, 2, kept, 1).unwrap(), "again");
    keep(&store, 2, sealed(3)).unwrap();
    assert!(
        !store.write().drop_older(&ID, 2, [9; 16], 1).unwrap(),
        "another"
    );
    assert!(
        !store.write().drop_older(&ID, 2, kept, 3).unwrap(),
        "is old itself"
    );
    assert_eq!(epochs(&store, 2), [1, 3]);
    assert!(store.write().drop_older(&ID, 2, kept, 1).unwrap());
    assert_eq!(epochs(&store, 2), [3]);
    assert!(
        store.write().drop_older(&ID, 2, kept, 1).unwrap(),
        "asked again"
    );
    store.read().flush().unwrap();
    let after = after_a_kill(dir.path(), "dropped");
    assert_eq!(epochs(&after, 2), [3]);
    // The next start does not know what became of an earlier write.
    after.read().write_fragment(2, sealed(1), "p").unwrap();
    assert!(
        !after.write().drop_older(&ID, 2, kept, 1).unwrap(),
        "restarted"
    );
}

/// Another retirement may go on beside this one, and other fragments may be here.
#[test]
fn only_what_is_old_enough_goes() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_one_device(dir.path());
    for epoch in [1, 2, 3] {
        store.read().write_fragment(2, sealed(epoch), "p").unwrap();
        store.read().write_fragment(4, sealed(epoch), "p").unwrap();
    }
    keep(&store, 2, sealed(3)).unwrap();
    assert!(store.write().drop_older(&ID, 2, [3; 16], 1).unwrap());
    store.read().flush().unwrap();
    for store in [store, after_a_kill(dir.path(), "dropped")] {
        assert_eq!(epochs(&store, 2), [2, 3]);
        assert_eq!(epochs(&store, 4), [1, 2, 3]);
    }
}

/// The space of what was dropped is used again, and that of what was refused.
#[test]
fn no_space_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_one_device(dir.path());
    keep(&store, 2, sealed(1)).unwrap();
    store.read().write_chunk(sealed(1), "p").unwrap();
    store.read().flush().unwrap();
    let used = store.read().device.capacity().0;
    let refused = keep_as(&store, 2, sealed(2), [0; 32]);
    assert!(refused.is_err(), "other bytes than were sent");
    assert!(keep_as(&store, WHOLE_COPY, sealed(2), [0; 32]).is_err());
    assert_eq!(
        (epochs(&store, 2), epochs(&store, WHOLE_COPY)),
        (vec![1], vec![1])
    );
    assert_eq!(store.read().device.capacity().0, used);
    keep(&store, 2, sealed(2)).unwrap();
    keep(&store, 2, sealed(2)).unwrap();
    keep(&store, WHOLE_COPY, sealed(2)).unwrap();
    assert!(store.write().drop_older(&ID, 2, [2; 16], 1).unwrap());
    store.read().flush().unwrap();
    assert_eq!(store.read().device.capacity().0, used);
}

/// A whole copy changes in one step, with what is known about it, and only to a later epoch.
#[test]
fn a_whole_copy_is_replaced_by_a_later_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_one_device(dir.path());
    let nothing = keep(&store, WHOLE_COPY, sealed(3));
    assert!(matches!(nothing, Err(ChunkError::NotFound(_))));
    store.read().write_chunk(sealed(2), "p").unwrap();
    store.read().increment_refcount(&ID).unwrap();
    store.write().set_retention_hold(&ID, "h").unwrap();
    for epoch in [1, 2] {
        keep(&store, WHOLE_COPY, sealed(epoch)).unwrap();
        assert_eq!(epochs(&store, WHOLE_COPY), [2]);
    }
    keep(&store, WHOLE_COPY, sealed(3)).unwrap();
    for store in [store, after_a_kill(dir.path(), "killed")] {
        assert_eq!(epochs(&store, WHOLE_COPY), [3]);
        assert_eq!(store.read().refcount(&ID).unwrap(), 2);
        let store = store.read();
        let chunks = store.chunks.lock().unwrap();
        assert_eq!(chunks[&ID].record.retention_holds, ["h"]);
        assert_eq!(chunks[&ID].record.pool_name, "p");
    }
}

/// Clients need the rest of the room.
#[test]
fn a_node_that_is_nearly_full_takes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_one_device(dir.path());
    store.read().write_fragment(2, sealed(1), "p").unwrap();
    store.read().write_chunk(sealed(1), "p").unwrap();
    let (used, total) = store.read().device.capacity();
    let most = total - total / crate::store::STAYS_FREE;
    // As few pieces as a device gives.
    let mut filled = Vec::new();
    let mut left = most - used;
    while left > 0 {
        let some = left.min(kiseki_block::MAX_EXTENT_PAYLOAD_BYTES);
        filled.push(store.read().device.alloc(some).unwrap());
        left -= some;
    }
    let refused = keep(&store, 2, sealed(2)).unwrap_err();
    assert!(refused.to_string().contains("free"), "{refused}");
    assert_eq!(epochs(&store, 2), [1]);
    let refused = keep(&store, WHOLE_COPY, sealed(2)).unwrap_err();
    assert!(refused.to_string().contains("free"), "{refused}");
    assert_eq!(epochs(&store, WHOLE_COPY), [1]);
    // What it has got already takes no more room. It has it in memory only, as after a restart.
    store.read().write_fragment(2, sealed(2), "p").unwrap();
    keep(&store, 2, sealed(2)).unwrap();
    let kept = sealed(2).auth_tag;
    assert!(store.write().drop_older(&ID, 2, kept, 1).unwrap());
    assert!(keep(&store, 2, sealed(3)).is_err());
    for extent in &filled {
        store.read().device.free(extent).unwrap();
    }
    keep(&store, 2, sealed(3)).unwrap();
}

/// An empty file is a whole copy of nothing.
#[test]
fn an_empty_copy_is_replaced_too() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_one_device(dir.path());
    let empty = |epoch| Envelope {
        ciphertext: Vec::new(),
        ..sealed(epoch)
    };
    store.read().write_chunk(empty(1), "p").unwrap();
    keep(&store, WHOLE_COPY, empty(2)).unwrap();
    assert_eq!(store.read().read_chunk(&ID).unwrap(), empty(2));
}

fn slow_device(dir: &Path) -> (Arc<Slow>, PersistentChunkStore) {
    let device = Arc::new(Slow {
        device: FileBackedDevice::init(&dir.join("a"), 64 << 20).unwrap(),
        syncs: Mutex::default(),
        fails: AtomicBool::new(false),
        at_write: Mutex::default(),
        at_read: Mutex::default(),
    });
    let devices = vec![Ok(Arc::clone(&device) as Arc<dyn DeviceBackend>)];
    let store = PersistentChunkStore::from_devices(devices, &dir.join("meta")).unwrap();
    store.set_sync_per_write(false);
    store.write_fragment(2, sealed(1), "p").unwrap();
    store.write_chunk(sealed(1), "p").unwrap();
    store.flush().unwrap();
    (device, store)
}

/// A store on a device that does `at_write`, with the pool, at its first write from then on.
fn on_a_device_that(
    dir: &Path,
    at_write: impl FnOnce(&DevicePool, &ChunkFlusher, &Slow) + Send + 'static,
) -> Store {
    let (device, store) = slow_device(dir);
    let (pool, flusher, slow) = (Arc::clone(&store.pool), store.flusher(), device.clone());
    let at_write = move || at_write(&pool, &flusher, &slow);
    *device.at_write.lock().unwrap() = Some(Box::new(at_write));
    RwLock::new(store)
}

/// The system reports data that it could not write once, and to whoever asks first: here the
/// server's flush, of a node with one device.
#[test]
fn a_failure_that_another_flush_was_told_of_is_no_yes() {
    for index in [2, WHOLE_COPY] {
        let dir = tempfile::tempdir().unwrap();
        let store = on_a_device_that(dir.path(), |_, flusher, device| {
            device.fails.store(true, Ordering::SeqCst);
            assert!(flusher.flush().is_err());
            device.fails.store(false, Ordering::SeqCst);
        });
        assert!(keep(&store, index, sealed(2)).is_err());
        assert_eq!(epochs(&store, index), [1]);
        keep(&store, index, sealed(2)).unwrap();
        assert_eq!(epochs(&store, index).last(), Some(&2));
    }
}

/// The part is on the disk, and the record that says where is not.
#[test]
fn without_its_record_a_part_is_no_yes() {
    for index in [2, WHOLE_COPY] {
        let dir = tempfile::tempdir().unwrap();
        let (device, store) = slow_device(dir.path());
        let slow = Arc::clone(&device);
        let from_now = move || slow.fails.store(true, Ordering::SeqCst);
        *device.at_read.lock().unwrap() = Some(Box::new(from_now));
        let store = RwLock::new(store);
        assert!(keep(&store, index, sealed(2)).is_err());
        assert!(keep(&store, index, sealed(2)).is_err(), "asked again");
        device.fails.store(false, Ordering::SeqCst);
        if index == 2 {
            let mut store = store.write();
            assert!(!store.drop_older(&ID, 2, sealed(2).auth_tag, 1).unwrap());
        }
        keep(&store, index, sealed(2)).unwrap();
    }
}

/// While the disk works nobody has to wait for the store, and what is done to it then counts.
#[test]
fn the_store_is_not_locked_while_the_disk_works() {
    for index in [2, WHOLE_COPY] {
        let dir = tempfile::tempdir().unwrap();
        let (device, store) = slow_device(dir.path());
        let store = RwLock::new(store);
        let (says, hears) = std::sync::mpsc::channel();
        *device.syncs.lock().unwrap() = Some(says);
        std::thread::scope(|s| {
            let kept = s.spawn(|| keep(&store, index, sealed(2)));
            hears.recv().unwrap();
            let mut alone = store.try_write().expect("the store is free");
            if index == WHOLE_COPY {
                alone.delete_chunk_force(&ID).unwrap();
            } else {
                let pool = Arc::clone(&alone.pool);
                pool.set_state(&device.device_id(), PlaceState::Evacuating);
            }
            drop(alone);
            let refused = kept.join().unwrap().unwrap_err();
            if index == WHOLE_COPY {
                assert!(matches!(refused, ChunkError::NotFound(_)), "{refused}");
            } else {
                assert!(refused.to_string().contains("emptied"), "{refused}");
            }
        });
        let there: &[u64] = if index == WHOLE_COPY { &[] } else { &[1] };
        assert_eq!(epochs(&store, index), there);
        store.read().flush().unwrap();
        // With the chunk its fragments went, and what was written for it is not kept.
        let there = there.len() as u64 * 2 * 5000u64.next_multiple_of(4096);
        assert_eq!(store.read().device.capacity().0, there, "{index}");
    }
}

/// A device that is emptied is not synced with the others.
#[test]
fn what_is_on_a_device_that_was_set_apart_is_no_yes() {
    let dir = tempfile::tempdir().unwrap();
    let store = on_a_device_that(dir.path(), |pool, _, device| {
        pool.set_state(&device.device_id(), PlaceState::Evacuating);
        pool.sync_apart(&device.device_id()).unwrap();
    });
    assert!(keep(&store, 2, sealed(2)).is_err());
    assert_eq!(epochs(&store, 2), [1]);
}

/// What is recorded on a device that is away does not come back with it.
#[test]
fn an_older_one_on_a_device_that_is_away_goes_too() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path();
    let store = RwLock::new(open_devices(at, &["a", "b"]));
    // On both devices, whichever is taken first.
    for n in 0..8 {
        let id = ChunkId([n; 32]);
        let part = Envelope {
            chunk_id: id,
            ..sealed(1)
        };
        store.read().write_fragment(2, part, "p").unwrap();
    }
    store.read().flush().unwrap();
    drop(store);
    let store = RwLock::new(open_devices(at, &["a", "!b"]));
    let away: Vec<_> = (0..8)
        .map(|n| ChunkId([n; 32]))
        .filter(|id| store.read().fragment_sets(id, 2).is_empty())
        .collect();
    assert!(!away.is_empty(), "none is on b");
    for id in &away {
        let part = Envelope {
            chunk_id: *id,
            ..sealed(2)
        };
        keep(&store, 2, part).unwrap();
        assert!(store.write().drop_older(id, 2, [2; 16], 1).unwrap());
    }
    store.read().flush().unwrap();
    drop(store);
    let store = RwLock::new(open_devices(at, &["a", "b"]));
    for id in &away {
        let sets = store.read().fragment_sets(id, 2);
        assert_eq!(sets, [StoredSet::of(&sealed(2))]);
    }
}
