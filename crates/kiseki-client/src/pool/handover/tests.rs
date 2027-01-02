use std::os::fd::AsFd as _;
use std::sync::mpsc;

use super::*;
use crate::pool::remove_abandoned;
use crate::pool::tests::{content, part, there, There, OWNER, TAKES};

const ROOMY: u64 = 1 << 20;
const SPACE: Uuid = Uuid::from_u128(9);

/// What the next one who asks is told, and what it asked. Its pool is `from`.
fn tells(from: &There, says: Says, with_lock: bool) -> (mpsc::Receiver<Asks>, String) {
    let door = from.pool.listen().unwrap();
    let (told, asked) = mpsc::channel();
    let lock = from.pool.lock().try_clone_to_owned().unwrap();
    std::thread::spawn(move || {
        let (stream, _) = door.accept().unwrap();
        told.send(question(&stream).unwrap()).unwrap();
        let with = [lock.as_fd(), door.as_fd()];
        answer(&stream, &says, if with_lock { &with } else { &[] }).unwrap();
    });
    (asked, from.pool.id().to_owned())
}

/// `I-CC2`: the second one opens what the first one sealed, under the key that it was given, and
/// seals its own under another one.
#[test]
fn the_second_program_has_all_that_the_first_one_kept() {
    let from = there(ROOMY);
    let (first, second) = (part(1, 5, 0), part(1, 5, 1));
    assert!(from.keep(first, true) && from.keep(second, true));
    let key = from.pool.key.read().clone().unwrap();
    let handed = from.pool.hand_over().unwrap();
    assert!(!from.keep(part(2, 1, 0), false));
    assert!(from.pool.serve(&first).is_none());
    assert!(from.pool.hand_over().is_none());
    let next = handed.next;
    let staged = vec![Dataset {
        path: "/a".to_owned(),
        bytes: 2000,
        files: vec![(first.file, 5)],
    }];
    let (_asked, id) = tells(&from, Says::HandedOver(handed, staged.clone()), true);
    let taken = take_over(from.dir.path(), &id, OWNER, SPACE, ROOMY).unwrap();
    assert_eq!(taken.staged, staged);
    // The first one ends, and its files are the other's. So is the size that the next mounts see.
    from.pool.release_others(&HashSet::new());
    let size = std::fs::read(from.dir.path().join(&id).join("size")).unwrap();
    assert_eq!(size, (2 * TAKES).to_le_bytes());
    from.pool.remove_files();
    let dir = from.dir;
    drop(from.pool);
    assert_eq!(remove_abandoned(dir.path()).unwrap(), 0);
    let pool = taken.pool;
    assert_eq!(pool.bytes(), 2 * TAKES);
    for part in [first, second] {
        assert_eq!(pool.serve(&part).unwrap()[..], content(&part)[..]);
    }
    let own = pool.key.read().clone().unwrap();
    assert!(
        own.bytes.as_bytes() != key.bytes.as_bytes(),
        "a number under it can come twice"
    );
    assert_eq!(own.next.load(Ordering::SeqCst), next, "a name of a file");
    // What it was given is pinned, until it is released.
    pool.release_others(&HashSet::from([(first.file, 5)]));
    assert_eq!(pool.bytes(), 2 * TAKES);
    pool.release_others(&HashSet::new());
    assert_eq!(pool.bytes(), 0);
    pool.remove_files();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn whoever_asks_says_for_whom_and_how_much_it_may_keep() {
    let from = there(ROOMY);
    let (asked, id) = tells(&from, Says::Refused("it was dropped".to_owned()), false);
    let e = take_over(from.dir.path(), &id, OWNER, SPACE, 77)
        .err()
        .unwrap();
    assert!(e.to_string().contains("it was dropped"));
    let Asks::HandOver {
        tenant,
        whose,
        namespace,
        max_bytes,
    } = asked.recv().unwrap()
    else {
        panic!("it asked for something else");
    };
    assert_eq!((tenant, whose), (OWNER.tenant, OWNER.whose));
    assert_eq!((namespace, max_bytes), (SPACE, 77));
}

/// Without the lock of this very pool, the next mount that starts would take its files away.
#[test]
fn a_pool_without_its_lock_is_not_taken_over() {
    let from = there(ROOMY);
    let handed = from.pool.hand_over().unwrap();
    let (_asked, id) = tells(&from, Says::HandedOver(handed, Vec::new()), false);
    assert!(take_over(from.dir.path(), &id, OWNER, SPACE, ROOMY).is_err());

    let (from, other) = (there(ROOMY), there(ROOMY));
    let handed = from.pool.hand_over().unwrap();
    let id = from.pool.id();
    let lock = || other.pool.lock().try_clone_to_owned().unwrap();
    let taken = Pool::take_over(from.dir.path(), id, lock(), &handed, OWNER, ROOMY);
    assert_eq!(taken.err().unwrap().kind(), ErrorKind::InvalidData);
}

#[test]
fn a_question_that_is_too_long_or_unknown_is_not_read() {
    let ask = |bytes: &[u8]| {
        let (mut from, to) = UnixStream::pair().unwrap();
        from.write_all(bytes).unwrap();
        drop(from);
        question(&to).map(|_| ()).map_err(|e| e.kind())
    };
    let long = (LONGEST_QUESTION + 1).to_be_bytes();
    assert_eq!(ask(&long), Err(ErrorKind::InvalidData));
    let unknown = [&1_u64.to_be_bytes()[..], &[99]].concat();
    assert_eq!(ask(&unknown), Err(ErrorKind::InvalidData));
    assert_eq!(ask(&[0; 5]), Err(ErrorKind::UnexpectedEof));
    let known = postcard::to_allocvec(&Asks::Status).unwrap();
    let known = [&(known.len() as u64).to_be_bytes()[..], &known].concat();
    assert_eq!(ask(&known), Ok(()));
}

/// The pool can be on its way to a mount just then.
#[test]
fn a_question_that_nobody_answers_is_asked_again() {
    let from = there(ROOMY);
    let door = from.pool.listen().unwrap();
    let answers = std::thread::spawn(move || {
        drop(door.accept().unwrap());
        let (stream, _) = door.accept().unwrap();
        question(&stream).unwrap();
        answer(&stream, &Says::Staged(Vec::new()), &[]).unwrap();
    });
    let (says, with) = ask(from.dir.path(), from.pool.id(), &Asks::Status).unwrap();
    assert!(matches!(says, Says::Staged(sets) if sets.is_empty()) && with.is_empty());
    answers.join().unwrap();
}

/// A word now and then is not enough: it is asked within a time, whoever asks.
#[test]
fn a_question_has_to_come_to_its_end() {
    let (mut from, to) = UnixStream::pair().unwrap();
    let writes = std::thread::spawn(move || {
        from.write_all(&200_u64.to_be_bytes()).unwrap();
        while from.write_all(&[0]).is_ok() {
            std::thread::sleep(SAYS_WITHIN / 8);
        }
    });
    let began = Instant::now();
    assert!(question(&to).is_err());
    assert!(began.elapsed() < 2 * SAYS_WITHIN, "{:?}", began.elapsed());
    drop(to);
    writes.join().unwrap();
}

/// Nor does an answer wait for one who takes a piece now and then.
#[test]
fn an_answer_has_to_come_to_its_end() {
    let (from, mut to) = UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        let mut piece = vec![0; 32 << 10];
        while std::io::Read::read(&mut to, &mut piece).is_ok_and(|read| read > 0) {
            std::thread::sleep(SAYS_WITHIN / 4);
        }
    });
    let began = Instant::now();
    let long = Says::Refused("x".repeat(4 << 20));
    assert!(answer(&from, &long, &[]).is_err());
    assert!(began.elapsed() < 2 * SAYS_WITHIN, "{:?}", began.elapsed());
}

/// An id comes from outside. It is a name, and not a way to another directory.
#[test]
fn what_is_no_id_is_not_asked() {
    let from = there(ROOMY);
    let _door = from.pool.listen().unwrap();
    let above = from.dir.path().file_name().unwrap().to_str().unwrap();
    let id = format!("../{above}/{}", from.pool.id());
    let e = ask(from.dir.path(), &id, &Asks::Status).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
}
