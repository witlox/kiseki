use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::super::ledger::Ledger;
use super::super::merge::List;
use super::super::segment::Segment;
use super::super::spool::Spool;
use super::super::tests::{record, tenant};
use super::super::{Outcome, Record};
use super::*;
use crate::operations::recorder::Taken;

/// An audit group and a store.
#[derive(Default)]
pub struct State {
    pub ledger: Ledger,
    pub files: Vec<HandOver>,
    pub begun: Vec<Vec<Record>>,
    pub objects: HashMap<uuid::Uuid, Vec<u8>>,
    /// So many calls fail before anything was done.
    pub away: usize,
    /// So many hand-overs are carried out, and nobody is told.
    pub answers_lost: usize,
    /// The store loses so many.
    pub store_away: usize,
    /// So often what was stored is not safe yet.
    pub unsettled: usize,
    /// It does not answer when it is told of begun requests.
    pub silent: bool,
    pub asked: usize,
    /// Segments are removed before they are merged.
    pub merge_refused: bool,
    /// So many deletions fail.
    pub deletes_fail: usize,
    /// What was asked of the store and told to the group.
    pub order: Vec<&'static str>,
}

#[derive(Clone, Default)]
pub struct There(pub Arc<Mutex<State>>);

fn fails(count: &mut usize) -> Result<(), NotTaken> {
    if *count == 0 {
        return Ok(());
    }
    *count -= 1;
    Err(NotTaken("away".into()))
}

impl Group for There {
    async fn begun(
        &self,
        node: NodeId,
        spool: Uuid,
        records: Vec<Record>,
    ) -> Result<Vec<OrgId>, NotTaken> {
        let silent = {
            let mut state = self.0.lock().unwrap();
            state.asked += 1;
            state.silent
        };
        if silent {
            std::future::pending::<()>().await;
        }
        let mut state = self.0.lock().unwrap();
        fails(&mut state.away)?;
        let refused = state.ledger.begun(node, spool, &records);
        state.begun.push(records);
        Ok(refused)
    }

    async fn position(&self, node: NodeId, of: Start) -> Result<Position, NotTaken> {
        let mut state = self.0.lock().unwrap();
        fails(&mut state.away)?;
        Ok(state.ledger.position(node, of))
    }

    async fn hand_over(&self, file: HandOver) -> Result<(), NotTaken> {
        let mut state = self.0.lock().unwrap();
        fails(&mut state.away)?;
        let taken = state.ledger.hand_over(&file);
        taken.map_err(|e| NotTaken(e.to_string()))?;
        state.files.push(file);
        state.order.push("hand over");
        fails(&mut state.answers_lost)
    }
}

impl Objects for There {
    async fn put(&self, id: CompositionId, bytes: Vec<u8>) -> Result<(), NotTaken> {
        let mut state = self.0.lock().unwrap();
        fails(&mut state.store_away)?;
        state.order.push("put");
        state.objects.insert(id.0, bytes);
        Ok(())
    }

    async fn settle(&self) -> Result<(), NotTaken> {
        let mut state = self.0.lock().unwrap();
        state.order.push("settle");
        fails(&mut state.unsettled)
    }

    async fn get(&self, id: CompositionId) -> Result<Vec<u8>, NotTaken> {
        let state = self.0.lock().unwrap();
        let bytes = state.objects.get(&id.0).cloned();
        bytes.ok_or_else(|| NotTaken("not there".into()))
    }

    async fn delete(&self, id: CompositionId) -> Result<(), NotTaken> {
        let mut state = self.0.lock().unwrap();
        fails(&mut state.deletes_fail)?;
        state.objects.remove(&id.0);
        Ok(())
    }
}

impl List for There {
    async fn mergeable(
        &self,
        node: NodeId,
        without: Vec<CompositionId>,
    ) -> Result<Vec<Vec<Stored>>, NotTaken> {
        Ok(self.0.lock().unwrap().ledger.mergeable(node, &without))
    }

    async fn merge(
        &self,
        node: NodeId,
        from: Vec<CompositionId>,
        into: Stored,
    ) -> Result<bool, NotTaken> {
        let mut state = self.0.lock().unwrap();
        Ok(!state.merge_refused && state.ledger.merge(node, &from, &into))
    }
}

impl There {
    /// What an auditor finds in the segments of the only node, each one checked.
    pub fn records(&self, of: OrgId) -> Vec<Record> {
        let state = self.0.lock().unwrap();
        let mut found = Vec::new();
        for stored in state.ledger.of(of).into_iter().flat_map(|t| t.segments) {
            let bytes = &state.objects[&stored.object.0];
            assert_eq!(hash(bytes), stored.hash);
            let segment = Segment::decode(bytes.as_slice().into()).unwrap();
            let head = Head {
                node: NodeId(7),
                tenant: of,
            };
            assert_eq!(segment.head(), &head);
            let records = segment.records(of).unwrap();
            let ends = (records[0].sequence, records[records.len() - 1].sequence);
            assert_eq!(
                (ends, records.len() as u64),
                (stored.sequences, stored.records)
            );
            found.extend(records);
        }
        found
    }

    pub fn position(&self) -> Position {
        let any = super::super::ledger::tests::start(1);
        self.0.lock().unwrap().ledger.position(NodeId(7), any)
    }
}

const NOW: u64 = 1_000_000;

fn shipper(there: &There) -> Shipper<There, There> {
    Shipper::new(NodeId(7), there.clone(), there.clone(), || NOW)
}

fn of(owner: u128, sequence: u64, at_ms: u64) -> Record {
    Record {
        tenant: tenant(owner),
        at_ms,
        ..record(sequence)
    }
}

fn taken(records: Vec<Record>, complete_to_ms: u64) -> Taken {
    Taken {
        records,
        lost: Vec::new(),
        complete_to_ms,
        begun: Vec::new(),
    }
}

/// The spool's files, the oldest first.
fn paths(dir: &Path) -> Vec<std::path::PathBuf> {
    let all = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    let mut files: Vec<_> = all
        .filter(|p| p.extension().is_some_and(|e| e == "spool"))
        .collect();
    // One start each, and less than ten files.
    files.sort();
    files
}

/// A file for each, of one start of the node.
fn files(dir: &Path, begins: u64, each: &[Taken]) -> (Spool, Vec<Closed>) {
    let (mut spool, _) = Spool::open(dir, begins).unwrap();
    let closed = each.iter().map(|taken| {
        spool.append(taken).unwrap();
        spool.cut().unwrap()
    });
    let closed = closed.collect();
    (spool, closed)
}

#[tokio::test]
async fn each_tenant_gets_segments_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let first = taken(vec![of(1, 1, 110), of(2, 1, 111), of(1, 2, 112)], 120);
    let second = taken(vec![of(1, 3, 125)], 130);
    let (_spool, files) = files(dir.path(), 100, &[first, second]);
    let mut shipper = shipper(&there);
    for file in &files {
        shipper.ship(file).await;
    }
    let one = [of(1, 1, 110), of(1, 2, 112), of(1, 3, 125)];
    assert_eq!(there.records(tenant(1)), one);
    assert_eq!(there.records(tenant(2)), [of(2, 1, 111)]);
    let state = there.0.lock().unwrap();
    let told = &state.files[0];
    assert_eq!((told.segments.len(), told.complete_to_ms), (2, 120));
    let s = told.segments.iter().find(|s| s.tenant == tenant(1));
    assert_eq!(s.map(|s| (s.records, s.ended_ms)), Some((2, (110, 112))));
    // The second has nothing of tenant 2, and says of the node that nothing is missing.
    let told = &state.files[1];
    assert_eq!((told.segments.len(), told.complete_to_ms), (1, 130));
    assert_eq!((told.missing_ms, told.ended), (None, false));
    assert_eq!(told.after, Some(state.files[0].file));
    // And no file is there but the one that is written to.
    assert_eq!(paths(dir.path()).len(), 1);
}

/// The command was carried out, and the answer was lost: the file is not handed over twice.
#[tokio::test(start_paused = true)]
async fn a_lost_answer_doubles_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    there.0.lock().unwrap().answers_lost = 1;
    let each = [
        taken(vec![of(1, 1, 110)], 120),
        taken(vec![of(1, 2, 125)], 130),
    ];
    let (_spool, files) = files(dir.path(), 100, &each);
    let mut shipper = shipper(&there);
    for file in &files {
        shipper.ship(file).await;
    }
    assert_eq!(there.0.lock().unwrap().files.len(), 2);
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110), of(1, 2, 125)]);
}

/// Nothing is dropped while the audit group or the store is away.
#[tokio::test(start_paused = true)]
async fn a_file_stays_until_it_was_taken() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    {
        let mut state = there.0.lock().unwrap();
        (state.away, state.store_away) = (3, 2);
    }
    let (_spool, files) = files(dir.path(), 100, &[taken(vec![of(1, 1, 110)], 120)]);
    let mut shipper = shipper(&there);
    for _ in 0..3 {
        assert!(shipper.attempt(&files[0]).await.is_err());
        assert_eq!(files[0].read().unwrap().records.len(), 1);
    }
    shipper.ship(&files[0]).await;
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110)]);
}

/// It crashed after the group had the file and before the file was removed.
#[tokio::test]
async fn a_file_that_was_taken_before_a_crash_is_not_taken_again() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (spool, files) = files(dir.path(), 100, &[taken(vec![of(1, 1, 110)], 120)]);
    let copy = paths(dir.path()).remove(0);
    let bytes = std::fs::read(&copy).unwrap();
    shipper(&there).ship(&files[0]).await;
    drop(spool);
    std::fs::write(&copy, bytes).unwrap();
    let (_spool, left) = Spool::open(dir.path(), 200).unwrap();
    let mut again = shipper(&there);
    for file in &left {
        again.ship(file).await;
    }
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110)]);
}

/// Between a crash and the next start nobody can say what was lost. After an orderly end
/// nothing was.
#[tokio::test]
async fn a_crash_leaves_a_gap_and_an_orderly_end_does_not() {
    for orderly in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let there = There::default();
        let mut shipper = shipper(&there);
        let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
        spool.append(&taken(vec![of(1, 1, 110)], 120)).unwrap();
        if orderly {
            spool.end().unwrap();
        } else {
            drop(spool);
        }
        let (mut spool, left) = Spool::open(dir.path(), 200).unwrap();
        for file in &left {
            shipper.ship(file).await;
        }
        spool.append(&taken(vec![of(1, 1, 205)], 210)).unwrap();
        shipper.ship(&spool.cut().unwrap()).await;
        let state = there.0.lock().unwrap();
        // The first start of a node has nothing before it.
        assert_eq!(state.files[0].missing_ms, None);
        let missing = (!orderly).then_some((120, 200));
        assert_eq!(state.files[1].missing_ms, missing, "orderly: {orderly}");
    }
}

/// The node's clock was ahead, and then it was corrected (`I-A8`).
#[tokio::test]
async fn times_are_never_ahead_and_never_go_back() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let ahead = taken(vec![of(1, 1, NOW - 9), of(1, 2, 5 * NOW)], 6 * NOW);
    let mut back = taken(vec![of(1, 3, NOW - 50), of(1, 4, NOW - 40)], NOW - 30);
    back.lost.push(Lost {
        tenant: tenant(2),
        from_ms: NOW - 45,
        to_ms: 5 * NOW,
        count: 3,
    });
    let (_spool, files) = files(dir.path(), 100, &[ahead, back]);
    let mut shipper = shipper(&there);
    for file in &files {
        shipper.ship(file).await;
    }
    let times: Vec<_> = there.records(tenant(1)).iter().map(|r| r.at_ms).collect();
    // The second file begins after the first.
    assert_eq!(times, [NOW - 9, NOW, NOW + 1, NOW + 1]);
    let state = there.0.lock().unwrap();
    let complete: Vec<_> = state.files.iter().map(|f| f.complete_to_ms).collect();
    assert_eq!(complete, [NOW + 1, NOW + 2]);
    let lost = state.files[1].lost[0];
    assert_eq!(
        (lost.from_ms, lost.to_ms, lost.count),
        (NOW + 1, NOW + 2, 3)
    );
}

/// Records that no segment can be made of are a gap, and keep nothing after them.
#[tokio::test]
async fn what_cannot_be_stored_is_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    // Out of order: a fault of the recorder.
    let wrong = taken(vec![of(1, 2, 110), of(1, 1, 111), of(2, 1, 112)], 120);
    let (_spool, files) = files(dir.path(), 100, &[wrong]);
    shipper(&there).ship(&files[0]).await;
    assert_eq!(there.records(tenant(2)), [of(2, 1, 112)]);
    let state = there.0.lock().unwrap();
    let gap = Lost {
        tenant: tenant(1),
        from_ms: 110,
        to_ms: 112,
        count: 2,
    };
    assert_eq!(state.files[0].lost, [gap]);
}

/// The same outcome with a start of the node that had no time to write anything.
#[tokio::test]
async fn a_file_without_a_frame_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (spool, files) = files(dir.path(), 100, &[taken(vec![of(1, 1, 110)], 120)]);
    drop(spool);
    let second = paths(dir.path()).pop();
    std::fs::write(second.unwrap(), []).unwrap();
    let mut shipper = shipper(&there);
    shipper.ship(&files[0]).await;
    let (mut spool, left) = Spool::open(dir.path(), 200).unwrap();
    assert_eq!(left.len(), 1);
    shipper.ship(&left[0]).await;
    shipper.ship(&spool.cut().unwrap()).await;
    let state = there.0.lock().unwrap();
    assert_eq!(state.files.len(), 2);
    assert_eq!(state.files[1].missing_ms, Some((120, 200)));
    drop(state);
    assert_eq!(there.position().complete_to_ms, 200);
    assert_eq!(there.records(tenant(1))[0].outcome, Outcome::Done);
}

/// In backpressure mode the group has a record that the node lost with its disk. The next
/// start puts it into a segment, and the group keeps it no longer.
#[tokio::test]
async fn a_begun_request_that_the_node_lost_gets_into_a_segment() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let mut shipper = shipper(&there);
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    let first = first_sequence(100);
    let begun = |sequence, at_ms| Record {
        outcome: Outcome::Begun,
        ..of(1, sequence, at_ms)
    };
    let (kept, gone) = (begun(first + 1, 110), begun(first + 2, 130));
    for record in [&kept, &gone] {
        let refused = there
            .begun(NodeId(7), spool.start().spool, vec![record.clone()])
            .await;
        assert_eq!(refused, Ok(vec![]));
    }
    spool.append(&taken(vec![kept.clone()], 120)).unwrap();
    drop(spool);
    let (mut spool, left) = Spool::open(dir.path(), 200).unwrap();
    // One of this start, which is in no file yet.
    let next = first_sequence(200) + 1;
    let of_now = there
        .begun(NodeId(7), spool.start().spool, vec![begun(next, 205)])
        .await;
    assert_eq!(of_now, Ok(vec![]));
    spool
        .append(&taken(vec![of(1, next + 1, 206)], 210))
        .unwrap();
    for file in left.iter().chain([&spool.cut().unwrap()]) {
        shipper.ship(file).await;
    }
    let records = there.records(tenant(1));
    assert_eq!(records, [kept, gone, of(1, next + 1, 206)]);
    let state = there.0.lock().unwrap();
    assert_eq!(state.files[1].missing_ms, Some((120, 200)));
}

/// Ship what a start found, and then one file of its own with `sequence`.
async fn next_start(dir: &Path, there: &There, now: u64, sequence: u64) -> Vec<bool> {
    let (mut spool, left) = Spool::open(dir, now).unwrap();
    let mut shipper = shipper(there);
    let mut taken_by_the_group = Vec::new();
    for file in &left {
        taken_by_the_group.push(shipper.ship(file).await);
    }
    let to = spool.complete_to_ms() + 10;
    spool
        .append(&taken(vec![of(1, sequence, to - 5)], to))
        .unwrap();
    taken_by_the_group.push(shipper.ship(&spool.cut().unwrap()).await);
    taken_by_the_group
}

fn missing(there: &There) -> Vec<Option<(u64, u64)>> {
    let state = there.0.lock().unwrap();
    state.files.iter().map(|f| f.missing_ms).collect()
}

/// Whether something may be missing is counted: the clock can be anything after a crash.
#[tokio::test]
async fn a_crash_leaves_a_gap_also_when_the_clock_went_back() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (spool, files) = files(dir.path(), 500, &[taken(vec![of(1, 1, 510)], 520)]);
    shipper(&there).ship(&files[0]).await;
    drop(spool);
    // The file that was written to is lost too.
    std::fs::remove_file(paths(dir.path()).pop().unwrap()).unwrap();
    next_start(dir.path(), &there, 90, 2).await;
    assert_eq!(missing(&there), [None, Some((520, 521))]);
}

/// The disk was replaced after an orderly stop. Nobody knows what was on it.
#[tokio::test]
async fn another_disk_leaves_a_gap() {
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let there = There::default();
    let (mut spool, _) = Spool::open(old.path(), 100).unwrap();
    spool.append(&taken(vec![of(1, 1, 110)], 120)).unwrap();
    shipper(&there).ship(&spool.end().unwrap()).await;
    assert!(there.position().ended);
    next_start(new.path(), &there, 200, 1).await;
    assert_eq!(missing(&there), [None, Some((120, 200))]);
    // Also if the first one of the new disk never got to be.
    let (spool, _) = Spool::open(tempfile::tempdir().unwrap().path(), 1).unwrap();
    let first = FileId {
        start: spool.start(),
        number: 1,
    };
    assert!(first.follows(&Position::default()));
    let second = FileId { number: 2, ..first };
    assert!(!second.follows(&Position::default()));
}

/// Power was lost, and the disk forgot that files were removed.
#[tokio::test]
async fn files_that_come_back_are_not_taken_again() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let each = [1, 2, 3].map(|n| taken(vec![of(1, n, 100 + 10 * n)], 105 + 10 * n));
    let (spool, files) = files(dir.path(), 100, &each);
    let copies: Vec<_> = paths(dir.path())
        .into_iter()
        .map(|p| (std::fs::read(&p).unwrap(), p))
        .collect();
    let mut shipper = shipper(&there);
    for file in &files {
        shipper.ship(file).await;
    }
    drop(spool);
    for (bytes, path) in copies {
        std::fs::write(path, bytes).unwrap();
    }
    next_start(dir.path(), &there, 200, 4).await;
    let records = there.records(tenant(1)).into_iter().map(|r| r.sequence);
    assert_eq!(records.collect::<Vec<_>>(), [1, 2, 3, 4]);
    assert_eq!(paths(dir.path()).len(), 1);
    // The group has them: they are not kept for somebody to look at.
    let all = std::fs::read_dir(dir.path()).unwrap();
    let all = all.map(|e| e.unwrap().path());
    let aside = all.filter(|p| p.extension().is_some_and(|e| e == "aside"));
    let aside: Vec<_> = aside.collect();
    assert!(aside.is_empty(), "{aside:?}");
}

/// One file cannot be read at all, and another one only at its beginning. Those behind them
/// get through, and what was there is a gap.
#[tokio::test(start_paused = true)]
async fn what_the_disk_cannot_read_is_a_gap_and_holds_nothing_up() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let each = [1, 2, 3, 4].map(|n| taken(vec![of(1, n, 100 + 10 * n)], 105 + 10 * n));
    let (_spool, files) = files(dir.path(), 100, &each);
    let on_disk = paths(dir.path());
    std::fs::remove_file(&on_disk[1]).unwrap();
    std::fs::create_dir(&on_disk[1]).unwrap();
    let bytes = std::fs::read(&on_disk[2]).unwrap();
    std::fs::write(&on_disk[2], &bytes[..bytes.len() - 1]).unwrap();
    let mut shipper = shipper(&there);
    for file in &files {
        shipper.ship(file).await;
    }
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110), of(1, 4, 140)]);
    assert_eq!(missing(&there), [None, Some((115, 125)), Some((125, 135))]);
}

/// A segment that a loss of power could take away is not the only copy.
#[tokio::test]
async fn a_file_stays_until_its_segments_are_safe() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    there.0.lock().unwrap().unsettled = 1;
    let (_spool, files) = files(dir.path(), 100, &[taken(vec![of(1, 1, 110)], 120)]);
    let mut shipper = shipper(&there);
    assert!(shipper.attempt(&files[0]).await.is_err());
    assert_eq!(there.0.lock().unwrap().files, []);
    assert_eq!(files[0].read().unwrap().records.len(), 1);
    shipper.attempt(&files[0]).await.unwrap();
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110)]);
}

/// Too many open files, or no memory: that says nothing about the file.
#[tokio::test(start_paused = true)]
async fn an_error_that_is_not_the_files_gives_nothing_up() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let each = [1, 2].map(|n| taken(vec![of(1, n, 100 + 10 * n)], 105 + 10 * n));
    let (_spool, files) = files(dir.path(), 100, &each);
    let first = paths(dir.path()).remove(0);
    let bytes = std::fs::read(&first).unwrap();
    std::fs::remove_file(&first).unwrap();
    // A name that leads to itself cannot be opened (ELOOP).
    std::os::unix::fs::symlink(&first, &first).unwrap();
    let mut shipper = shipper(&there);
    for _ in 0..2 * READS {
        assert!(shipper.attempt(&files[0]).await.is_err());
    }
    std::fs::remove_file(&first).unwrap();
    std::fs::write(&first, bytes).unwrap();
    for file in &files {
        shipper.ship(file).await;
    }
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110), of(1, 2, 120)]);
    assert_eq!(missing(&there), [None, None]);
}

/// Somebody removed it. Those behind it get through.
#[tokio::test(start_paused = true)]
async fn a_file_that_is_gone_is_a_gap_and_holds_nothing_up() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let each = [1, 2, 3].map(|n| taken(vec![of(1, n, 100 + 10 * n)], 105 + 10 * n));
    let (_spool, files) = files(dir.path(), 100, &each);
    std::fs::remove_file(paths(dir.path()).remove(1)).unwrap();
    let mut shipper = shipper(&there);
    for file in &files {
        let done = tokio::time::timeout(Duration::from_secs(3600), shipper.ship(file));
        done.await.unwrap();
    }
    assert_eq!(there.records(tenant(1)), [of(1, 1, 110), of(1, 3, 130)]);
    assert_eq!(missing(&there), [None, Some((115, 125))]);
}

/// Each file that cannot be read is tried as often as the first.
#[tokio::test(start_paused = true)]
async fn each_file_is_tried_as_often() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let each = [1, 2].map(|n| taken(vec![of(1, n, 100 + 10 * n)], 105 + 10 * n));
    let (_spool, files) = files(dir.path(), 100, &each);
    for path in &paths(dir.path())[..2] {
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
    }
    let mut shipper = shipper(&there);
    for file in &files {
        for _ in 1..READS {
            assert!(shipper.attempt(file).await.is_err());
        }
        shipper.attempt(file).await.unwrap();
    }
}

/// The directory was put back from a copy: the starts are counted from there again, and the
/// group has taken files of a later one. What is written now is new.
#[tokio::test]
async fn a_spool_that_was_put_back_loses_nothing_new() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    next_start(dir.path(), &there, 100, 1).await;
    let copy: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| (std::fs::read(&path).unwrap(), path))
        .collect();
    for (now, sequence) in [(200, 2), (300, 3), (400, 4)] {
        next_start(dir.path(), &there, now, sequence).await;
    }
    for path in std::fs::read_dir(dir.path()).unwrap() {
        std::fs::remove_file(path.unwrap().path()).unwrap();
    }
    for (bytes, path) in &copy {
        std::fs::write(path, bytes).unwrap();
    }
    next_start(dir.path(), &there, 500, 5).await;
    let records = there.records(tenant(1)).into_iter().map(|r| r.sequence);
    assert_eq!(records.collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
    let last = there.0.lock().unwrap().files.last().unwrap().clone();
    assert_eq!(last.file.start.before, Some(100));
    assert_eq!(last.missing_ms, Some((410, 500)));

    // The clock is behind as well, so that nobody can say which is newer: nothing is
    // deleted.
    for path in std::fs::read_dir(dir.path()).unwrap() {
        std::fs::remove_file(path.unwrap().path()).unwrap();
    }
    for (bytes, path) in &copy {
        std::fs::write(path, bytes).unwrap();
    }
    assert_eq!(next_start(dir.path(), &there, 150, 6).await, [false, false]);
    let aside = std::fs::read_dir(dir.path()).unwrap();
    let aside = aside.filter(|e| {
        let path = e.as_ref().unwrap().path();
        path.extension().is_some_and(|e| e == "aside")
    });
    // What was in the copy, and what was written now.
    assert_eq!(aside.count(), 2);
    // Which a later start does not hide.
    next_start(dir.path(), &there, 600, 7).await;
    assert_eq!(missing(&there).last(), Some(&Some((510, 600))));
}

/// What is told of requests that were begun is in one segment, however late the group heard
/// of them.
#[tokio::test]
async fn a_begun_request_of_which_the_group_hears_late_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let old = spool.start().spool;
    drop(spool);
    let each = [1, 2, 3].map(|n| taken(vec![of(1, n, 200 + 10 * n)], 205 + 10 * n));
    let (_spool, files) = files(dir.path(), 200, &each);
    let late = Record {
        outcome: Outcome::Begun,
        ..of(1, first_sequence(100) + 1, 110)
    };
    // Nothing was told of the first start, so its file is not there either.
    shipper(&there).ship(&files[0]).await;
    let begun = there.begun(NodeId(7), old, vec![late.clone()]).await;
    assert_eq!(begun, Ok(vec![]));
    for file in &files[1..] {
        // Each asks for the position again.
        shipper(&there).ship(file).await;
    }
    let found = |there: &There| {
        let all = there.records(tenant(1)).into_iter();
        all.filter(|r| r.sequence == late.sequence).count()
    };
    assert_eq!(found(&there), 0);
    let kept = there.0.lock().unwrap().ledger.of(tenant(1))[0]
        .begun
        .clone();
    assert_eq!(kept.as_slice(), std::slice::from_ref(&late));
    next_start(dir.path(), &there, 300, 4).await;
    assert_eq!(found(&there), 1);
    assert_eq!(
        there.0.lock().unwrap().ledger.of(tenant(1))[0].begun,
        [] as [Record; 0]
    );
}

/// The records of two spools are not in one order: each gets a segment of its own.
#[tokio::test]
async fn begun_requests_of_two_spools_are_not_mixed() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let begun = |sequence, at_ms| Record {
        outcome: Outcome::Begun,
        ..of(1, sequence, at_ms)
    };
    for (spool, sequence) in [(1, 9), (2, 3)] {
        let told = vec![begun(sequence, 50)];
        let told = there.begun(NodeId(7), Uuid::from_u128(spool), told).await;
        assert_eq!(told, Ok(vec![]));
    }
    next_start(dir.path(), &there, 100, 1).await;
    let state = there.0.lock().unwrap();
    let left = state.files[0].left.iter().map(|s| s.sequences);
    assert_eq!(left.collect::<Vec<_>>(), [(9, 9), (3, 3)]);
    assert_eq!(state.files[0].lost, []);
}

#[test]
fn only_what_comes_right_after_leaves_no_gap() {
    let start = super::super::ledger::tests::start;
    let id = |start, number| FileId { start, number };
    let at = |last, ended| Position {
        last: Some(last),
        ended,
        ..Position::default()
    };
    let last = id(start(1), 4);
    assert!(id(start(2), 1).follows(&at(last, true)));
    assert!(!id(start(2), 1).follows(&at(last, false)), "a crash");
    assert!(!id(start(3), 1).follows(&at(last, true)), "a start between");
    assert!(!id(start(2), 2).follows(&at(last, true)), "a file between");
    let other = Start {
        spool: Uuid::from_u128(1),
        ..start(2)
    };
    assert!(!id(other, 1).follows(&at(last, true)), "another disk");
    assert!(id(start(1), 5).follows(&at(last, false)));
    assert!(!id(start(1), 6).follows(&at(last, false)), "a file between");
}

/// A segment that a loss of power could take away is not told to the group.
#[tokio::test]
async fn the_group_hears_of_segments_when_they_are_safe() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (_spool, files) = files(dir.path(), 100, &[taken(vec![of(1, 1, 110)], 120)]);
    shipper(&there).ship(&files[0]).await;
    assert_eq!(
        there.0.lock().unwrap().order,
        ["put", "settle", "hand over"]
    );
}

/// What becomes of a node that is taken out of the cluster.
fn gone(there: &There, out_ms: u64) -> (Gone, bool) {
    let mut state = there.0.lock().unwrap();
    let remains = state.ledger.remains(NodeId(7)).unwrap();
    let (gone, bytes) = close(NodeId(7), &remains, out_ms, NOW);
    let bytes = bytes.into_iter().map(|(id, bytes)| (id.0, bytes));
    state.objects.extend(bytes);
    let done = state.ledger.gone(&gone);
    (gone, done)
}

fn gaps(there: &There) -> Vec<(u64, u64)> {
    let state = there.0.lock().unwrap();
    state.ledger.of(tenant(1))[0].missing_ms.clone()
}

/// Two requests ended in the same millisecond. The record of one was handed over, and the node
/// died with that of the other.
#[tokio::test]
async fn a_gap_has_the_last_millisecond_too() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (_spool, left) = files(dir.path(), 5, &[taken(vec![of(1, 1, 100)], 100)]);
    shipper(&there).ship(&left[0]).await;
    assert!(gone(&there, NOW).1);
    let during = gaps(&there)[0];
    assert!((during.0..during.1).contains(&100), "{during:?}");
}

/// It died, and what was only on its disk is lost with it. That a request was begun is not.
#[tokio::test]
async fn a_node_that_is_gone_leaves_a_gap_and_what_it_had_begun() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (spool, left) = files(dir.path(), 5, &[taken(vec![of(1, 1, 90)], 100)]);
    shipper(&there).ship(&left[0]).await;
    let begun = |sequence| Record {
        outcome: Outcome::Begun,
        ..of(1, sequence, 150)
    };
    let id = spool.start().spool;
    let told = vec![begun(2), begun(3)];
    there.begun(NodeId(7), id, told.clone()).await.unwrap();

    let (gone, done) = gone(&there, NOW - 60_000);
    assert!(done);
    assert_eq!(
        there.records(tenant(1)),
        [vec![of(1, 1, 90)], told].concat()
    );
    assert_eq!(gaps(&there), [(99, NOW)]);
    {
        let mut state = there.0.lock().unwrap();
        // The answer was lost.
        assert!(state.ledger.gone(&gone));
        assert_eq!(state.ledger.remains(NodeId(7)), None);
        let about = &state.ledger.of(tenant(1))[0];
        assert_eq!((about.complete_to_ms, about.begun.len()), (NOW, 0));
        assert_eq!(about.segments.len(), 2);
    }
}

#[tokio::test]
async fn a_node_that_stopped_when_it_was_taken_out_leaves_no_gap() {
    for (ended, out_ms, wanted) in [
        (true, 100, vec![]),
        // It is seen a little later.
        (true, 100 + SEEN_LATE_MS, vec![]),
        // It may have been started again since, and nobody heard of it.
        (true, 101 + SEEN_LATE_MS, vec![(99, NOW)]),
        (false, 100, vec![(99, NOW)]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let there = There::default();
        let (spool, left) = files(dir.path(), 5, &[taken(vec![of(1, 1, 90)], 100)]);
        let mut shipper = shipper(&there);
        shipper.ship(&left[0]).await;
        if ended {
            shipper.ship(&spool.end().unwrap()).await;
        }
        assert!(gone(&there, out_ms).1);
        assert_eq!(gaps(&there), wanted, "{ended} {out_ms}");
    }
}

/// What it still has is better than the gap.
#[tokio::test]
async fn a_node_that_comes_back_hands_over_what_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let (spool, left) = files(
        dir.path(),
        5,
        &[
            taken(vec![of(1, 1, 90)], 100),
            taken(vec![of(1, 2, 190)], 200),
        ],
    );
    let mut shipper = shipper(&there);
    shipper.ship(&left[0]).await;
    assert!(gone(&there, NOW).1);
    shipper.ship(&left[1]).await;
    shipper.ship(&spool.end().unwrap()).await;
    let numbers: Vec<u64> = there
        .records(tenant(1))
        .iter()
        .map(|r| r.sequence)
        .collect();
    assert_eq!(numbers, [1, 2]);
    // And is gone again, with nothing more missing.
    assert!(gone(&there, NOW).1);
    assert_eq!(gaps(&there), [(99, NOW)]);
}

/// The clock was ahead, and was set back while the group was away. What comes later has a later
/// time, and nothing is outside of what the node's records are complete to.
#[tokio::test]
async fn times_go_on_after_a_clock_was_set_back() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let first = taken(vec![of(1, 1, 150), of(1, 2, 120)], 125);
    let second = taken(vec![of(1, 3, 126)], 130);
    let (_spool, files) = files(dir.path(), 100, &[first, second]);
    let mut shipper = shipper(&there);
    for file in &files {
        assert!(shipper.ship(file).await);
    }
    let times = there.records(tenant(1)).into_iter().map(|r| r.at_ms);
    assert_eq!(times.collect::<Vec<_>>(), [150, 150, 151]);
    assert_eq!(there.position().complete_to_ms, 152);
}

/// Thousands of records may end in a millisecond. Two segments of a tenant share none all the
/// same, or none of them could ever leave without the next (`I-A8`).
#[tokio::test]
async fn no_two_segments_have_records_of_one_millisecond() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let busy = |from: u64| taken((from..from + 5).map(|n| of(1, n, 150)).collect(), 150);
    let (_spool, files) = files(dir.path(), 100, &[busy(1), busy(6), busy(11)]);
    let mut shipper = shipper(&there);
    for file in &files {
        assert!(shipper.ship(file).await);
    }
    let segments = there.0.lock().unwrap().files.clone();
    let segments = segments.iter().flat_map(|f| &f.segments);
    let ended: Vec<_> = segments.map(|s| s.ended_ms).collect();
    assert_eq!(ended, [(150, 150), (151, 151), (152, 152)]);
}

/// Nor do two that are made at once, and what comes after them is later.
#[test]
fn what_two_starts_left_can_be_told_apart() {
    let begun = [(70, 1), (71, 2)].map(|(spool, n)| (Uuid::from_u128(spool), of(1, n, NOW)));
    let remains = Remains {
        complete_to_ms: 100,
        begun: begun.to_vec(),
        ..Remains::default()
    };
    let (gone, _) = close(NodeId(7), &remains, NOW, NOW);
    let ended: Vec<_> = gone.left.iter().map(|s| s.ended_ms).collect();
    assert_eq!(ended, [(NOW, NOW), (NOW + 1, NOW + 1)]);
    assert_eq!(gone.at_ms, NOW + 2);
}
