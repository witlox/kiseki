use std::sync::atomic::AtomicU64;

use super::*;

pub(super) const OWNER: Owner = Owner {
    tenant: Uuid::from_u128(1),
    whose: [7; 16],
};
pub(super) const TAKES: u64 = 1000 + 20;

/// A disk as the test says: all bytes, free ones, and what others have. The last counts who asked.
#[derive(Clone, Default)]
pub(super) struct Disk(Arc<[AtomicU64; 4]>, Arc<Mutex<()>>);

impl Disk {
    pub(super) fn roomy() -> Self {
        let this = Self::default();
        this.set(1 << 40, 1 << 40, 0);
        this
    }

    fn set(&self, total: u64, free: u64, others: u64) {
        for (at, to) in self.0.iter().zip([total, free, others]) {
            at.store(to, Ordering::Relaxed);
        }
    }

    fn get(&self, at: usize) -> u64 {
        self.0[at].load(Ordering::Relaxed)
    }
}

impl DiskSpace for Disk {
    fn space(&self) -> std::io::Result<(u64, u64)> {
        self.0[3].fetch_add(1, Ordering::SeqCst);
        let _hangs = self.1.lock();
        Ok((self.get(0), self.get(1)))
    }

    fn of_others(&self) -> u64 {
        self.get(2)
    }
}

pub(super) struct There {
    pub(super) dir: tempfile::TempDir,
    disk: Disk,
    pub(super) pool: Pool,
}

pub(super) fn there(max_bytes: u64) -> There {
    let dir = tempfile::tempdir().unwrap();
    let disk = Disk::roomy();
    let dirs = dirs::PoolDirs::make(dir.path()).unwrap();
    let pool = Pool::with(
        dirs,
        Box::new(disk.clone()),
        Key::new().unwrap(),
        OWNER,
        max_bytes,
    );
    There { dir, disk, pool }
}

impl There {
    pub(super) fn keep(&self, part: Part, is_pinned: bool) -> bool {
        let plain = content(&part);
        self.pool
            .keep(part, &plain, &digest_of(&plain), is_pinned)
            .is_ok()
    }

    /// The names of what is on the disk.
    pub(super) fn files(&self) -> Vec<std::path::PathBuf> {
        let parts = self.dir.path().join(self.pool.id()).join("parts");
        let all = std::fs::read_dir(parts).unwrap();
        all.map(|entry| entry.unwrap().path()).collect()
    }

    /// The next question looks at the disk again.
    fn look_again(&self) {
        *self.pool.looked.lock() = None;
    }
}

pub(super) fn part(file: u128, version: u64, number: u64) -> Part {
    Part {
        namespace: Uuid::from_u128(9),
        file: Uuid::from_u128(file),
        version,
        number,
    }
}

/// 1000 bytes, others for each part.
pub(super) fn content(part: &Part) -> Vec<u8> {
    let seed = u64::try_from(part.file.as_u128()).unwrap() * 31 + part.version * 7 + part.number;
    (0..1000).map(|at| ((at + seed) % 251) as u8).collect()
}

#[test]
fn a_part_comes_back_as_it_was_and_only_for_its_version() {
    let there = there(1 << 20);
    let (this, other) = (part(1, 5, 0), part(1, 6, 0));
    assert!(there.keep(this, false));
    assert_eq!(there.pool.serve(&this).unwrap()[..], content(&this)[..]);
    assert!(there.pool.serve(&other).is_none());
    assert!(there.pool.serve(&part(1, 5, 1)).is_none());
    assert_eq!(there.pool.bytes(), TAKES);
    // A second time it is there already, and takes nothing.
    assert!(there.keep(this, false));
    assert_eq!((there.pool.bytes(), there.files().len()), (TAKES, 1));
}

#[test]
fn what_does_not_have_its_hash_is_not_kept() {
    let there = there(1 << 20);
    let plain = content(&part(1, 1, 0));
    let of_another = digest_of(b"another");
    let no = Err(NotKept::Refused);
    assert_eq!(
        there.pool.keep(part(1, 1, 0), &plain, &of_another, false),
        no
    );
    assert_eq!(there.pool.keep(part(1, 1, 0), &plain, &[], false), no);
    assert_eq!((there.pool.bytes(), there.files().len()), (0, 0));
}

/// `I-CC2`: whoever has the disk has nothing. The files say neither content nor what they are.
#[test]
fn the_disk_has_no_plaintext() {
    use std::os::unix::fs::PermissionsExt as _;
    let there = there(1 << 20);
    let this = part(1, 5, 0);
    assert!(there.keep(this, false));
    let file = &there.files()[0];
    let raw = std::fs::read(file).unwrap();
    assert_eq!(raw.len() as u64, TAKES);
    let plain = content(&this);
    let shown = raw
        .windows(16)
        .any(|some| plain.windows(16).any(|of| of == some));
    assert!(!shown);
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(file), 0o600);
    assert_eq!(mode(&there.dir.path().join(there.pool.id())), 0o700);
}

#[test]
fn a_changed_file_is_a_miss_and_goes() {
    let there = there(1 << 20);
    let this = part(1, 5, 0);
    for change in [
        |raw: &mut Vec<u8>| raw[10] ^= 1,
        |raw: &mut Vec<u8>| raw.truncate(500),
        |raw: &mut Vec<u8>| raw.push(0),
        Vec::clear,
    ] {
        assert!(there.keep(this, false));
        let file = &there.files()[0];
        let mut raw = std::fs::read(file).unwrap();
        change(&mut raw);
        std::fs::write(file, raw).unwrap();
        assert!(there.pool.serve(&this).is_none());
        assert!(!there.pool.has(&this));
        assert_eq!((there.pool.bytes(), there.files().len()), (0, 0));
    }
}

/// The seal binds what a part is: one file in the place of another is a miss.
#[test]
fn no_part_passes_for_another() {
    let there = there(1 << 20);
    let (one, two) = (part(1, 5, 0), part(1, 5, 1));
    assert!(there.keep(one, false) && there.keep(two, false));
    let mut files = there.files();
    files.sort();
    let first = std::fs::read(&files[0]).unwrap();
    std::fs::write(&files[1], first).unwrap();
    assert!(there.pool.serve(&two).is_none());
    assert!(there.pool.serve(&one).is_some());
}

/// Each field, also where the nonce is right.
#[test]
fn the_seal_binds_whose_and_what_and_how_long() {
    let there = there(1 << 20);
    let this = part(1, 5, 0);
    let bound = there.pool.bound(&this, 1000);
    let others = [
        Part {
            namespace: Uuid::nil(),
            ..this
        },
        Part {
            file: Uuid::nil(),
            ..this
        },
        Part { version: 6, ..this },
        Part { number: 1, ..this },
    ];
    for other in others {
        assert_ne!(bound, there.pool.bound(&other, 1000));
    }
    assert_ne!(bound, there.pool.bound(&this, 999));
    let theirs = [
        Owner {
            whose: [8; 16],
            ..OWNER
        },
        Owner {
            tenant: Uuid::nil(),
            ..OWNER
        },
    ];
    for owner in theirs {
        let dirs = dirs::PoolDirs::make(there.dir.path()).unwrap();
        let disk = Box::new(there.disk.clone());
        let other = Pool::with(dirs, disk, Key::new().unwrap(), owner, 1 << 20);
        assert_ne!(bound, other.bound(&this, 1000));
    }
}

#[test]
fn what_was_not_used_for_longest_goes_first() {
    let there = there(3 * TAKES);
    for number in 0..3 {
        assert!(there.keep(part(1, 1, number), false));
    }
    assert!(there.pool.serve(&part(1, 1, 0)).is_some());
    assert!(there.keep(part(1, 1, 3), false));
    let here: Vec<_> = (0..4).map(|n| there.pool.has(&part(1, 1, n))).collect();
    assert_eq!(here, [true, false, true, true]);
    assert_eq!((there.pool.bytes(), there.files().len()), (3 * TAKES, 3));
}

#[test]
fn a_replaced_version_goes_first_and_a_pinned_part_never() {
    let there = there(3 * TAKES);
    assert!(there.keep(part(1, 1, 0), true));
    assert!(there.keep(part(2, 1, 0), false));
    assert!(there.keep(part(3, 1, 0), false));
    // File 3 was used last, but has another version now.
    there
        .pool
        .has_version(part(3, 1, 0).namespace, part(3, 1, 0).file, 2);
    assert!(there.keep(part(4, 1, 0), false));
    let here = |file| there.pool.has(&part(file, 1, 0));
    assert_eq!(
        [here(1), here(2), here(3), here(4)],
        [true, true, false, true]
    );
    // A pinned one stays, however long nobody used it.
    assert!(there.keep(part(5, 1, 0), false) && there.keep(part(6, 1, 0), false));
    assert!(here(1) && here(5) && here(6));
    // Unless its file was replaced.
    there
        .pool
        .has_version(part(1, 1, 0).namespace, part(1, 1, 0).file, 2);
    assert!(there.keep(part(7, 1, 0), false));
    assert!(!here(1) && here(5) && here(6) && here(7));
}

#[test]
fn pinned_parts_leave_no_room_for_others() {
    let there = there(2 * TAKES);
    assert!(there.keep(part(1, 1, 0), true) && there.keep(part(1, 1, 1), true));
    assert!(!there.keep(part(2, 1, 0), false));
    assert!(!there.keep(part(1, 1, 2), true));
    assert_eq!((there.pool.bytes(), there.files().len()), (2 * TAKES, 2));
}

/// Nothing goes for a part that would not fit in any case.
#[test]
fn a_part_larger_than_the_pool_takes_nothing_away() {
    let there = there(2 * TAKES);
    assert!(there.keep(part(1, 1, 0), false));
    let large = vec![1; 3000];
    let hash = digest_of(&large);
    let no = Err(NotKept::NoRoom);
    assert_eq!(there.pool.keep(part(2, 1, 0), &large, &hash, false), no);
    assert!(there.pool.has(&part(1, 1, 0)));
}

#[test]
fn all_pools_take_four_fifths_of_the_disk_and_none_writes_when_it_is_full() {
    let there = there(1 << 30);
    // 80 % of 10 000 is room for seven, and others have two of them.
    there.disk.set(10_000, 10_000 - 2 * TAKES, 2 * TAKES);
    there.look_again();
    let kept = (0..9).filter(|n| there.keep(part(1, 1, *n), false)).count();
    assert_eq!((kept, there.files().len()), (9, 5));
    there.disk.set(1 << 40, (1 << 40) / 100 * 9, 0);
    there.look_again();
    assert!(!there.keep(part(2, 1, 0), false));
    assert!(there.pool.serve(&part(1, 1, 8)).is_some());
    there.disk.set(1 << 40, (1 << 40) / 100 * 11, 0);
    there.look_again();
    assert!(there.keep(part(2, 1, 0), false));
}

#[test]
fn a_wiped_pool_serves_and_takes_nothing() {
    let there = there(1 << 20);
    let this = part(1, 1, 0);
    assert!(there.keep(this, true));
    let left = there.files();
    there.pool.wipe();
    assert!(there.pool.serve(&this).is_none());
    assert!(!there.keep(this, true));
    assert_eq!(there.pool.bytes(), 0);
    assert_eq!(there.files(), left, "the wipe does not wait for the disk");
    there.pool.remove_files();
    assert!(!there.dir.path().join(there.pool.id()).exists());
}

/// A wipe while a part is on its way to the disk or from it.
#[test]
fn a_wipe_meanwhile_wins() {
    let there = there(1 << 30);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|on| {
        for thread in 0..4_u128 {
            let (there, stop) = (&there, &stop);
            on.spawn(move || {
                let mut number = 0;
                while !stop.load(Ordering::SeqCst) {
                    let this = part(thread, 1, number);
                    there.keep(this, false);
                    let is_wiped = there.pool.is_wiped();
                    let served = there.pool.serve(&this);
                    assert!(!(is_wiped && served.is_some()));
                    number += 1;
                }
            });
        }
        std::thread::sleep(Duration::from_millis(50));
        there.pool.wipe();
        std::thread::sleep(Duration::from_millis(20));
        stop.store(true, Ordering::SeqCst);
    });
    assert!(there.pool.index.lock().files.is_empty());
}

/// Two nonces under one key would tell the content.
#[test]
fn no_number_is_used_twice() {
    let there = there(2 * TAKES);
    let mut seen = std::collections::HashSet::new();
    for number in 0..20 {
        assert!(there.keep(part(1, 1, number), false));
        for (_, kept) in there.pool.index.lock().files.values().flatten() {
            seen.insert(kept.number);
        }
    }
    assert_eq!(seen.len(), 20);
}

/// Another user can write what they like about the size of their pool.
#[test]
fn others_have_no_more_than_what_is_used() {
    let there = there(1 << 30);
    there.disk.set(1 << 40, 1 << 40, u64::MAX);
    there.look_again();
    assert!(there.keep(part(1, 1, 0), false));
    // What this pool has is not theirs.
    let all = 6 * TAKES;
    for number in 1..4 {
        there.disk.set(all, all - number * TAKES, u64::MAX);
        there.look_again();
        assert!(there.keep(part(1, 1, number), false));
        assert_eq!(there.files().len() as u64, number + 1);
    }
}

/// Only one looks at the disk, and a disk that is slow to say how full it is holds up no other.
#[test]
fn nobody_waits_for_who_looks_at_the_disk() {
    let there = there(1 << 30);
    let hangs = there.disk.1.lock();
    there.look_again();
    let asked = there.disk.get(3);
    std::thread::scope(|scope| {
        let looks = scope.spawn(|| there.keep(part(1, 1, 0), false));
        while there.disk.get(3) == asked {
            std::thread::yield_now();
        }
        let other = scope.spawn(|| there.keep(part(2, 1, 0), false));
        let began = Instant::now();
        while !other.is_finished() && began.elapsed().as_secs() < 10 {
            std::thread::yield_now();
        }
        let (waits, hung) = (!other.is_finished(), !looks.is_finished());
        drop(hangs);
        assert!(!waits && hung);
        assert!(other.join().unwrap() && looks.join().unwrap());
    });
}

/// A part that is written while the pool ends goes with it, and one that comes later is not
/// written.
#[test]
fn the_end_of_a_pool_waits_for_who_writes() {
    let there = there(1 << 30);
    let plain = content(&part(1, 1, 0));
    let seal = || {
        let hash = digest_of(&plain);
        there.pool.seal(part(1, 1, 0), &plain, &hash, false)
    };
    let (early, late) = (seal().unwrap(), seal().unwrap());
    // It has begun to write, and looks at the disk.
    let hangs = there.disk.1.lock();
    there.look_again();
    let asked = there.disk.get(3);
    std::thread::scope(|scope| {
        let writes = scope.spawn(|| there.pool.put(&early));
        while there.disk.get(3) == asked {
            std::thread::yield_now();
        }
        let ends = scope.spawn(|| there.pool.remove_files());
        while !there.pool.is_wiped() {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!ends.is_finished());
        drop(hangs);
        assert_eq!(writes.join().unwrap(), Err(NotKept::Refused));
        ends.join().unwrap();
    });
    assert_eq!(there.pool.put(&late), Err(NotKept::Refused));
    assert_eq!(seal().err(), Some(NotKept::Refused));
    assert_eq!(there.pool.bytes(), 0);
    assert_eq!(std::fs::read_dir(there.dir.path()).unwrap().count(), 0);
}

/// Two parts are never sealed with the same nonce: the same content would show, and more than that.
#[test]
fn the_same_content_is_not_sealed_alike() {
    let there = there(1 << 30);
    let seal = |file| {
        let hash = digest_of(b"same");
        there
            .pool
            .seal(part(file, 1, 0), b"same", &hash, false)
            .unwrap()
    };
    let all: Vec<_> = (0..9).map(|file| seal(file).bytes[..4].to_vec()).collect();
    for (n, one) in all.iter().enumerate() {
        assert!(!all[..n].contains(one));
    }
}

/// `I-CC7`: what a wrong CRC was sealed with is a miss, too.
#[test]
fn a_part_whose_crc_is_wrong_is_a_miss() {
    let there = there(1 << 30);
    let this = part(1, 1, 0);
    assert!(there.keep(this, false));
    let (number, key) = {
        let mut index = there.pool.index.lock();
        let kept = index.get_mut(&this).unwrap();
        (kept.number, Arc::clone(&kept.key))
    };
    let mut text = content(&this);
    let len = text.len();
    text.extend_from_slice(&[0; TRAILER]);
    let bound = there.pool.bound(&this, len);
    let sealed =
        Aead::new().seal_with_nonce(key.bytes.as_zeroizing(), Key::nonce(number), &text, &bound);
    let file = there.files().pop().unwrap();
    std::fs::write(file, sealed.unwrap()).unwrap();
    assert!(there.pool.serve(&this).is_none());
}

/// `I-CC7`: nothing stays of a part that could not be written, and it takes no room.
#[test]
fn half_a_part_is_none() {
    let there = there(1 << 30);
    let key = there.pool.key.read().clone().unwrap();
    // Something has its name already, so it fails. What is there goes, too.
    let next = key.next.load(Ordering::Relaxed);
    let parts = there.dir.path().join(there.pool.id()).join("parts");
    std::fs::write(parts.join(format!("{next:016x}")), b"half").unwrap();
    assert!(!there.keep(part(1, 1, 0), false));
    assert_eq!((there.files().len(), there.pool.bytes()), (0, 0));
    assert!(there.keep(part(1, 1, 0), false));
}

/// What is remembered is as much as it may be and no more, whether it is many small parts or a few.
#[test]
fn the_opened_parts_take_no_more_memory_than_they_may() {
    let mut index = Index::default();
    let mut remember = |number: u64, len: u64| {
        let content = Arc::new(Zeroizing::new(vec![0; usize::try_from(len).unwrap()]));
        index.remember(part(1, 1, number), &content);
        let bytes: usize = index.opened.iter().map(|(_, content)| content.len()).sum();
        (index.opened.len(), bytes as u64)
    };
    for number in 0..100 {
        let n = (number + 1).min(64);
        assert_eq!(remember(number, 10), (usize::try_from(n).unwrap(), 10 * n));
    }
    for number in 100..120 {
        let (_, bytes) = remember(number, PART);
        assert!(bytes <= OPENED_BYTES, "{bytes}");
    }
    assert_eq!(remember(120, PART), (8, OPENED_BYTES));
    assert_eq!(remember(121, 1), (8, 7 * PART + 1));
}

/// Who reads on in small steps does not have the same part opened each time. What is remembered is
/// not much, and goes with the key.
#[test]
fn the_last_parts_are_not_opened_again() {
    let there = there(1 << 30);
    let last = 64;
    for number in 0..=last {
        assert!(there.keep(part(1, 1, number), false));
        assert!(there.pool.serve(&part(1, 1, number)).is_some());
    }
    for file in there.files() {
        std::fs::remove_file(file).unwrap();
    }
    for number in 1..=last {
        let content_of = there.pool.serve(&part(1, 1, number)).unwrap();
        assert_eq!(content_of[..], content(&part(1, 1, number))[..]);
    }
    assert!(there.pool.serve(&part(1, 1, 0)).is_none());
    let one = Arc::downgrade(&there.pool.serve(&part(1, 1, 1)).unwrap());
    assert_eq!(one.strong_count(), 1);
    there.pool.wipe();
    assert_eq!(one.strong_count(), 0);
    assert!(there.pool.serve(&part(1, 1, 1)).is_none());
}

/// `I-CC2`: the key stays out of a swap and of core dumps whatever program has the pool.
#[test]
fn the_page_of_the_key_is_locked_and_in_no_core_dump() {
    let there = there(1 << 30);
    let key = there.pool.key.read().clone().unwrap();
    let at = key.bytes.as_bytes().as_ptr() as usize;
    let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let mut is_in = false;
    let flags = maps.lines().find_map(|line| {
        let range = line
            .split(' ')
            .next()
            .and_then(|range| range.split_once('-'));
        let hex = |text| usize::from_str_radix(text, 16).ok();
        if let Some((Some(from), Some(to))) = range.map(|(from, to)| (hex(from), hex(to))) {
            is_in = (from..to).contains(&at);
        }
        line.strip_prefix("VmFlags:").filter(|_| is_in)
    });
    let flags: Vec<_> = flags.unwrap().split_whitespace().collect();
    assert!(flags.contains(&"lo") && flags.contains(&"dd"), "{flags:?}");
}
