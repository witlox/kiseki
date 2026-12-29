use super::super::tests::tenant;
use super::*;
use crate::operations::tests::record;

fn taken(records: Vec<Record>, complete_to_ms: u64) -> Taken {
    Taken {
        records,
        lost: Vec::new(),
        complete_to_ms,
        begun: Vec::new(),
    }
}

fn names(dir: &Path) -> usize {
    let names = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    let files = names.filter(|p| p.extension().is_some_and(|e| e == ENDING));
    files.count()
}

#[test]
fn what_was_added_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, left) = Spool::open(dir.path(), 7).unwrap();
    let start = spool.start();
    assert_eq!((start.before, start.incarnation, left), (None, 7, vec![]));
    spool
        .append(&taken(vec![record(1), record(2)], 20))
        .unwrap();
    let lost = Lost {
        tenant: record(1).tenant,
        from_ms: 21,
        to_ms: 29,
        count: 5,
    };
    let mut gap = taken(vec![], 30);
    gap.lost.push(lost);
    spool.append(&gap).unwrap();
    spool.append(&taken(vec![record(3)], 40)).unwrap();
    let closed = spool.cut().unwrap();
    assert_eq!(closed.id, FileId { start, number: 1 });
    let contents = closed.read().unwrap();
    assert_eq!(contents.records, [record(1), record(2), record(3)]);
    assert_eq!(contents.lost, [lost]);
    assert_eq!((contents.covers, contents.ended), (Some((7, 40)), false));
    assert!(!contents.damaged);
    // The next file has only what came after.
    spool.append(&taken(vec![record(4)], 50)).unwrap();
    let next = spool.cut().unwrap().read().unwrap();
    assert_eq!(
        (next.records, next.covers),
        (vec![record(4)], Some((40, 50)))
    );
    closed.remove().unwrap();
    closed.remove().unwrap();
    assert_eq!(names(dir.path()), 2);
}

fn lost(whose: u128, (from_ms, to_ms): (u64, u64), count: u64) -> Lost {
    Lost {
        tenant: tenant(whose),
        from_ms,
        to_ms,
        count,
    }
}

fn losing(lost: &[Lost], complete_to_ms: u64) -> Taken {
    Taken {
        lost: lost.to_vec(),
        ..taken(vec![], complete_to_ms)
    }
}

/// A tenant without a place loses something in every frame: that is told once in a file, and
/// does not fill the disk.
#[test]
fn a_loss_that_goes_on_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool
        .append(&losing(&[lost(1, (100, 110), 2)], 110))
        .unwrap();
    for n in 11..100 {
        let more = [lost(1, (n * 10, n * 10 + 5), 3)];
        spool.append(&losing(&more, n * 10 + 5)).unwrap();
    }
    spool
        .append(&losing(&[lost(2, (996, 997), 1)], 997))
        .unwrap();
    // 91 frames of 13 bytes. With what was lost in it each would have twice as many.
    assert!(spool.written() < 91 * 16, "{}", spool.written());
    let first = spool.cut().unwrap().read().unwrap();
    let all = [lost(1, (100, 995), 2 + 89 * 3), lost(2, (996, 997), 1)];
    assert_eq!(
        (&first.lost[..], first.covers),
        (&all[..], Some((100, 997)))
    );

    // The next file tells of its own.
    spool
        .append(&losing(&[lost(1, (998, 999), 1)], 1000))
        .unwrap();
    let next = spool.end().unwrap().read().unwrap();
    assert_eq!(
        (&next.lost[..], next.ended),
        (&[lost(1, (998, 999), 1)][..], true)
    );
}

/// I-NG7: the number is not on the disk yet when the node crashes, and what is there does not
/// look complete.
#[test]
fn a_crash_does_not_hide_a_loss() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    let both = [lost(1, (100, 110), 2), lost(2, (105, 106), 1)];
    spool.append(&losing(&both, 110)).unwrap();
    spool
        .append(&losing(&[lost(1, (300, 310), 7)], 400))
        .unwrap();
    drop(spool);
    let (_, left) = Spool::open(dir.path(), 500).unwrap();
    let there = left[0].read().unwrap();
    // So many at least, and up to the end of what is known.
    let all = [lost(1, (100, 400), 2), lost(2, (105, 400), 1)];
    assert_eq!(
        (&there.lost[..], there.covers),
        (&all[..], Some((100, 400)))
    );
}

/// The numbers are in the file, the next one cannot be made, and it goes on in this one.
#[test]
fn a_loss_after_the_numbers_is_told_too() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool
        .append(&losing(&[lost(1, (100, 110), 2)], 110))
        .unwrap();
    let may = |mode| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode));
    may(0o500).unwrap();
    assert!(spool.cut().is_err());
    may(0o700).unwrap();
    spool
        .append(&losing(&[lost(1, (120, 130), 1)], 140))
        .unwrap();
    let there = spool.closed().read().unwrap();
    let both = [lost(1, (100, 110), 2), lost(1, (120, 140), 1)];
    assert_eq!(there.lost, both);
}

/// A crash can cut the last frame off anywhere, and can leave anything in it.
#[test]
fn a_frame_that_was_cut_off_ends_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 1).unwrap();
    spool.append(&taken(vec![record(1)], 10)).unwrap();
    let whole = usize::try_from(spool.written()).unwrap();
    spool.append(&taken(vec![record(2)], 20)).unwrap();
    let closed = spool.cut().unwrap();
    let bytes = fs::read(&closed.path).unwrap();
    for end in whole + 1..bytes.len() {
        fs::write(&closed.path, &bytes[..end]).unwrap();
        let contents = closed.read().unwrap();
        assert_eq!(contents.records, [record(1)], "cut off at {end}");
        assert_eq!(contents.covers, Some((1, 10)));
        assert!(contents.damaged);
    }
    for at in whole..bytes.len() {
        let mut other = bytes.clone();
        other[at] ^= 0x40;
        fs::write(&closed.path, &other).unwrap();
        let contents = closed.read().unwrap();
        assert_eq!(contents.records, [record(1)], "another byte at {at}");
        assert_eq!(contents.covers, Some((1, 10)));
        assert!(contents.damaged);
    }
}

#[test]
fn a_restart_finds_what_was_left_and_begins_anew() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool.append(&taken(vec![record(1)], 110)).unwrap();
    spool.cut().unwrap();
    spool.append(&taken(vec![record(2)], 120)).unwrap();
    drop(spool);
    fs::write(dir.path().join("notes.txt"), "not ours").unwrap();
    // The clock went back: the incarnation goes on all the same.
    let (spool, left) = Spool::open(dir.path(), 50).unwrap();
    let start = spool.start();
    assert_eq!((start.before, start.incarnation), (Some(100), 101));
    let which: Vec<_> = left.iter().map(|f| f.id.place()).collect();
    assert_eq!(which, [(100, 1), (100, 2)]);
    assert_eq!(left[0].id.start.spool, start.spool);
    let last = left[1].read().unwrap();
    assert_eq!((last.covers, last.ended), (Some((110, 120)), false));
    assert_eq!(last.records, [record(2)]);
    // So does the time of the records.
    assert_eq!(spool.complete_to_ms(), 120);
}

/// It crashed right after the file was made: the one before says how far it was.
#[test]
fn an_empty_file_does_not_hide_where_the_last_one_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool.append(&taken(vec![record(1)], 900)).unwrap();
    let mut last = spool.cut().unwrap().id;
    last.number += 1;
    drop(spool);
    fs::write(path(dir.path(), last.start, last.number), []).unwrap();
    let (spool, left) = Spool::open(dir.path(), 200).unwrap();
    assert_eq!((left.len(), spool.complete_to_ms()), (2, 900));
}

/// Stopped in order, and that is told; any other end is not.
#[test]
fn an_orderly_end_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool.append(&taken(vec![record(1)], 110)).unwrap();
    spool.end().unwrap();
    let (_, left) = Spool::open(dir.path(), 200).unwrap();
    let last = left[0].read().unwrap();
    assert_eq!((last.covers, last.ended), (Some((100, 110)), true));
    assert_eq!(last.records, [record(1)]);
}

/// The disk took half a frame, as when it is full.
#[test]
fn half_a_frame_does_not_hide_the_next_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 1).unwrap();
    spool.append(&taken(vec![record(1)], 10)).unwrap();
    spool.file.write_all(&[9, 0, 0, 0, 1, 2]).unwrap();
    spool.torn = true;
    spool.append(&taken(vec![record(2)], 20)).unwrap();
    let contents = spool.cut().unwrap().read().unwrap();
    assert_eq!(contents.records, [record(1), record(2)]);
    assert_eq!((contents.covers, contents.damaged), (Some((1, 20)), false));
}

/// An error is told, and the file is whole after it.
#[test]
fn an_append_that_fails_leaves_what_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 1).unwrap();
    spool.append(&taken(vec![record(1)], 10)).unwrap();
    let good = std::mem::replace(
        &mut spool.file,
        OpenOptions::new().append(true).open("/dev/full").unwrap(),
    );
    assert!(spool.append(&taken(vec![record(2)], 20)).is_err());
    assert!(spool.torn, "a device cannot be shortened");
    spool.file = good;
    spool.append(&taken(vec![record(3)], 30)).unwrap();
    let contents = spool.cut().unwrap().read().unwrap();
    assert_eq!(contents.records, [record(1), record(3)]);
    assert!(!contents.damaged);
}

#[test]
fn nobody_else_on_the_machine_reads_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 1).unwrap();
    let mode = fs::metadata(spool.cut().unwrap().path)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// One frame has a limit, and what is taken at once has none.
#[test]
fn many_records_at_once_are_added_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    // Each seventh was made under a lease, and so was the last, which is alone in its frame.
    let many = (1..=2 * FRAME_RECORDS as u64 + 1).map(|n| Record {
        token: (n % 7 == 1).then_some(n),
        ..record(n)
    });
    let many: Vec<_> = many.collect();
    spool.append(&taken(many.clone(), 900)).unwrap();
    let file = spool.cut().unwrap();
    let whole = file.read().unwrap();
    assert_eq!(whole.records, many);
    assert_eq!(whole.covers, Some((100, 900)));
    // Cut off in the last frame: nothing is said to be complete that is not there.
    let path = file.path.clone();
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    let part = file.read().unwrap();
    assert_eq!(part.records, many[..2 * FRAME_RECORDS]);
    assert_eq!((part.covers, part.damaged), (Some((100, 100)), true));
}

/// A node that is upgraded reads what it had left, and one that is not reads what is new to it
/// without the tokens.
#[test]
fn the_tokens_come_after_what_there_was_before() {
    let of = |token| {
        let records = [Record { token, ..record(1) }];
        let adding = Adding {
            complete_to_ms: 5,
            records: &records,
            lost: &[],
            ended: false,
        };
        (
            postcard::to_allocvec(&adding).unwrap(),
            adding.framed().unwrap(),
        )
    };
    let (before, framed) = of(None);
    assert_eq!(body(&framed).unwrap().0, before);
    let (before, framed) = of(Some(9));
    let (now, _) = body(&framed).unwrap();
    assert!(now.starts_with(&before) && now.len() > before.len());
    assert_eq!(Added::read(now).unwrap().records[0].token, Some(9));
    let old: Added = postcard::from_bytes(now).unwrap();
    assert_eq!(old.records, [record(1)]);
    // Of a record that is not there.
    let wrong = postcard::to_allocvec(&vec![(1_u64, 9_u64)]).unwrap();
    assert!(Added::read(&[before, wrong].concat()).is_none());
}

/// Everything was handed over, so no file says it.
#[test]
fn a_start_is_counted_when_no_file_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let first = spool.start();
    spool.end().unwrap().remove().unwrap();
    assert_eq!(names(dir.path()), 0);
    // The clock is behind.
    let (spool, left) = Spool::open(dir.path(), 50).unwrap();
    let second = Start {
        before: Some(100),
        incarnation: 101,
        ..first
    };
    assert_eq!((spool.start(), left), (second, vec![]));
    spool.end().unwrap();
    // Nobody can read which it was. The files say it too.
    fs::write(dir.path().join(LAST_START), b"what").unwrap();
    let (spool, _) = Spool::open(dir.path(), 50).unwrap();
    let third = spool.start();
    assert_eq!((third.spool, third.before), (first.spool, Some(101)));
    // And nothing says it when the disk was replaced.
    let other = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(other.path(), 50).unwrap();
    assert_ne!(spool.start().spool, first.spool);
}

/// The disk is damaged in one place. The node starts all the same, and has the other files.
#[test]
fn a_file_that_cannot_be_read_keeps_nobody_from_starting() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool.append(&taken(vec![record(1)], 900)).unwrap();
    spool.cut().unwrap();
    let last = spool.end().unwrap();
    fs::remove_file(&last.path).unwrap();
    fs::create_dir(&last.path).unwrap();
    assert!(last.read().is_err());
    let (spool, left) = Spool::open(dir.path(), 200).unwrap();
    assert_eq!((left.len(), spool.complete_to_ms()), (2, 900));
    // Set aside, it is not found again.
    last.set_aside().unwrap();
    assert_eq!(Spool::open(dir.path(), 200).unwrap().1.len(), 2);
}
