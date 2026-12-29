use std::sync::Mutex;

use super::super::ledger::tests::{handed, NODE};
use super::super::ledger::{Answer as Told2, Change, Confirmed};
use super::super::merge::round;
use super::super::recorder::Lost;
use super::super::segment::Head;
use super::super::ship::tests::There;
use super::super::ship::{store, Group as _, HandOver, Stored};
use super::super::tests::{record, tenant};
use super::super::Record;
use super::*;

/// A segment with the records `numbers`, of which each ended at its number and 1000.
async fn segment(there: &There, numbers: std::ops::RangeInclusive<u64>) -> Stored {
    made(there, &numbers.map(record).collect::<Vec<_>>()).await
}

async fn made(there: &There, records: &[Record]) -> Stored {
    let head = Head {
        node: NODE,
        tenant: tenant(1),
    };
    let (stored, bytes) = store(head, records, 0).unwrap();
    there.put(stored.object, bytes).await.unwrap();
    stored
}

/// File `number` with these, complete to a millisecond after the last.
async fn hand_over(there: &There, number: u64, segments: Vec<Stored>) {
    let last = segments.iter().map(|s| s.ended_ms.1).max().unwrap();
    let file = HandOver {
        complete_to_ms: last + 1,
        ..handed(number, segments)
    };
    there.hand_over(file).await.unwrap();
}

/// `files` files with the records 1 and 2, 3 and 4, and so on. The pipeline is on.
async fn there(files: u64) -> There {
    let there = There::default();
    for n in 1..=files {
        let segment = segment(&there, 2 * n - 1..=2 * n).await;
        hand_over(&there, n, vec![segment]).await;
    }
    turn(&there, true);
    there
}

fn turn(there: &There, on: bool) {
    let tenant = tenant(1);
    let after = generation(there);
    let done = apply(there, &Change::Pipeline { tenant, on, after });
    assert_eq!(done, Told2::Done);
}

fn generation(there: &There) -> u64 {
    let there = there.0.lock().unwrap();
    there.ledger.pipeline(tenant(1)).generation
}

fn apply(there: &There, change: &Change) -> Told2 {
    there.0.lock().unwrap().ledger.apply(change)
}

/// `false` if it does not hold.
fn confirm(there: &There, fetched: &Fetched) -> bool {
    let change = Change::Confirm {
        tenant: tenant(1),
        generation: fetched.generation,
        of: vec![fetched.up_to],
        by: Confirmed {
            at_ms: 1,
            by: "receiver".to_owned(),
        },
    };
    apply(there, &change) == Told2::Holds(vec![NODE])
}

async fn answer<L: Lists>(lists: &L, there: &There) -> Vec<Part> {
    let (to, mut parts) = mpsc::channel(1);
    let mut all = Vec::new();
    let take = async {
        while let Some(part) = parts.recv().await {
            all.push(part);
        }
    };
    let give = async move { fetch(lists, there, tenant(1), 0, false, &to).await.unwrap() };
    tokio::join!(give, take);
    all
}

fn numbers(parts: &[Part]) -> Vec<u64> {
    let records = parts.iter().filter_map(|part| match part {
        Part::Records(records) => Some(records),
        _ => None,
    });
    records.flatten().map(|r| r.sequence).collect()
}

fn fetched(parts: &[Part]) -> Vec<&Fetched> {
    let all = parts.iter().filter_map(|part| match part {
        Part::Fetched(fetched) => Some(fetched),
        _ => None,
    });
    all.collect()
}

const NONE: [u64; 0] = [];

/// What was said last is confirmed, and the next answer has the rest.
#[tokio::test]
async fn an_answer_has_what_was_not_confirmed() {
    let there = there(3).await;
    let all = answer(&there, &there).await;
    assert_eq!(numbers(&all), [1, 2, 3, 4, 5, 6]);
    let to: Vec<_> = fetched(&all).iter().map(|f| f.up_to.to_ms).collect();
    assert_eq!(to, [1003, 1005, 1007]);
    assert!(!all.contains(&Part::More));

    assert!(confirm(&there, fetched(&all)[1]));
    let all = answer(&there, &there).await;
    assert!(matches!(
        &all[0],
        Part::Node {
            confirmed_ms: Some(1005),
            ..
        }
    ));
    assert_eq!(numbers(&all), [5, 6]);
    assert!(confirm(&there, fetched(&all)[0]));
    let all = answer(&there, &there).await;
    assert_eq!((numbers(&all), all.len()), (vec![], 1), "nothing is new");

    turn(&there, false);
    let (to, _parts) = mpsc::channel(1);
    let none = fetch(&there, &there, tenant(1), 0, false, &to).await;
    assert_eq!(none, Err(NoAnswer::NoPipeline));
}

/// Wherever a receiver stops, all that it confirms was sent to it.
#[tokio::test]
async fn whoever_stops_anywhere_has_what_they_confirm() {
    let there = There::default();
    // Those of the second file came late, and lie in the middle of the first.
    let wide: Vec<_> = [1, 5, 9].map(record).to_vec();
    let first = made(&there, &wide).await;
    hand_over(&there, 1, vec![first]).await;
    let (late, next) = (segment(&there, 3..=4).await, segment(&there, 10..=12).await);
    hand_over(&there, 2, vec![late, next]).await;
    turn(&there, true);
    let all = answer(&there, &there).await;
    assert_eq!(numbers(&all), [1, 5, 9, 3, 4, 10, 11, 12]);
    let mut said = 0;
    for (at, part) in all.iter().enumerate() {
        let Part::Fetched(fetched) = part else {
            continue;
        };
        said += 1;
        let sent = numbers(&all[..at]);
        let before = [1, 3, 4, 5, 9, 10, 11, 12].map(|n| n + 1000);
        let before = before.iter().filter(|ms| **ms < fetched.up_to.to_ms);
        for ms in before {
            assert!(sent.contains(&(ms - 1000)), "{ms} at {fetched:?}");
        }
    }
    assert_eq!(said, 3);
}

/// A large segment is confirmed in parts, and never in the middle of a millisecond.
#[tokio::test]
async fn a_receiver_gets_on_within_a_segment() {
    let there = There::default();
    let count = 2 * AT_ONCE as u64 + 1;
    let records = (1..=count).map(|n| Record {
        // Four end at a time.
        at_ms: 1000 + n / 4,
        ..record(n)
    });
    let one = made(&there, &records.collect::<Vec<_>>()).await;
    hand_over(&there, 1, vec![one]).await;
    turn(&there, true);
    let all = answer(&there, &there).await;
    assert_eq!(numbers(&all).len() as u64, count);
    let said = fetched(&all);
    let to: Vec<_> = said.iter().map(|f| f.up_to.to_ms).collect();
    assert_eq!(to, [1250, 1500, 1501]);
    assert!(confirm(&there, said[0]));
    let rest = numbers(&answer(&there, &there).await);
    assert_eq!((rest[0], *rest.last().unwrap()), (1000, count));
}

/// Time without a record is confirmed too, and so is a gap, which is told before.
#[tokio::test]
async fn gaps_are_told_until_they_are_confirmed() {
    let there = There::default();
    let mut file = handed(1, vec![]);
    (file.complete_to_ms, file.missing_ms) = (50, Some((10, 20)));
    file.lost = vec![Lost {
        tenant: tenant(1),
        from_ms: 30,
        to_ms: 31,
        count: 7,
    }];
    there.hand_over(file).await.unwrap();
    turn(&there, true);
    let all = answer(&there, &there).await;
    let head = |lost, missing_ms, confirmed_ms| Part::Node {
        node: NODE,
        complete_to_ms: 50,
        lost,
        missing_ms,
        removed_before_ms: 0,
        confirmed_ms: Some(confirmed_ms),
    };
    assert_eq!(all[0], head(vec![(30, 31, 7)], vec![(10, 20)], 0));
    let last = *fetched(&all)[0];
    assert_eq!(last.up_to.to_ms, 50);
    let mut some = last;
    some.up_to.to_ms = 20;
    assert!(confirm(&there, &some));
    let all = answer(&there, &there).await;
    assert_eq!(all[0], head(vec![(30, 31, 7)], vec![], 20));
    assert!(confirm(&there, &last));
    assert_eq!(answer(&there, &there).await, [head(vec![], vec![], 50)]);
}

/// Nothing is sent or confirmed past it until it can be read again, or the admin gives it up.
#[tokio::test]
async fn the_answer_stops_at_what_cannot_be_read() {
    let there = there(3).await;
    let damaged = there.0.lock().unwrap().ledger.of(tenant(1))[0].segments[1].object;
    let content = there.0.lock().unwrap().objects.remove(&damaged.0).unwrap();
    let all = answer(&there, &there).await;
    assert_eq!(numbers(&all), [1, 2]);
    assert!(
        matches!(all.last(), Some(Part::Unreadable { segment, records: 2, .. }) if *segment == damaged)
    );
    assert_eq!(fetched(&all).len(), 1);
    assert!(confirm(&there, fetched(&all)[0]));

    let give_up = |segment| Change::GiveUp {
        tenant: tenant(1),
        node: NODE,
        segment,
        generation: generation(&there),
    };
    let other = give_up(kiseki_common::ids::CompositionId(uuid::Uuid::nil()));
    assert_eq!(apply(&there, &other), Told2::NotNow);
    let readable = answer(&there, &there).await;
    assert_eq!(numbers(&readable), NONE);
    assert_eq!(apply(&there, &give_up(damaged)), Told2::Done);
    let without = answer(&there, &there).await;
    assert_eq!(numbers(&without), [5, 6]);
    // Whoever has the records after it knows that there were others.
    let says = |part: &Part| matches!(part, Part::Unreadable { segment, given_up: true, .. } if *segment == damaged);
    assert!(says(&without[1]), "{without:?}");
    let last = **fetched(&without).last().unwrap();
    assert_eq!(last.up_to.to_ms, 1007);
    // An auditor still sees that it is there. A pipeline that begins anew asks for it again.
    assert_eq!(there.of(tenant(1)).await.unwrap()[0].segments.len(), 3);
    // If it can be read after all, there is no need to go without it.
    there.0.lock().unwrap().objects.insert(damaged.0, content);
    assert_eq!(numbers(&answer(&there, &there).await), [3, 4, 5, 6]);
    turn(&there, false);
    assert_eq!(apply(&there, &give_up(damaged)), Told2::NotNow);
    turn(&there, true);
    assert_eq!(numbers(&answer(&there, &there).await), [1, 2, 3, 4, 5, 6]);
    // Also when it cannot: that somebody went without it was for the one before.
    there.0.lock().unwrap().objects.remove(&damaged.0);
    let anew = answer(&there, &there).await;
    assert_eq!(numbers(&anew), [1, 2]);
    assert!(!anew.iter().any(says), "{anew:?}");
}

/// Lists, the last one first.
struct Then<'a>(&'a There, Mutex<Option<Vec<Told>>>);

impl Lists for Then<'static> {
    async fn of(&self, tenant: OrgId) -> Result<Vec<Told>, NotTaken> {
        let first = self.1.lock().unwrap().take();
        match first {
            Some(old) => Ok(old),
            None => self.0.of(tenant).await,
        }
    }

    async fn pipeline(&self, tenant: OrgId) -> Result<PipelineOf, NotTaken> {
        self.0.pipeline(tenant).await
    }
}

/// The answer ends in order, and the next one has the segment that took their place.
#[tokio::test]
async fn an_answer_ends_where_segments_were_merged_meanwhile() {
    let there: &'static There = Box::leak(Box::new(there(20).await));
    let old = there.of(tenant(1)).await.unwrap();
    assert_eq!(round(NODE, there, there).await, Ok(1));
    let all = answer(&Then(there, Mutex::new(Some(old))), there).await;
    assert_eq!(numbers(&all), NONE);
    assert_eq!((fetched(&all).len(), all.last()), (0, Some(&Part::More)));
    let all = answer(there, there).await;
    assert_eq!(numbers(&all), (1..=40).collect::<Vec<_>>());
}

/// One node with much to give does not keep the others back.
#[tokio::test]
async fn an_answer_has_an_end() {
    let there = there(OF_A_NODE as u64 + 1).await;
    let all = answer(&there, &there).await;
    let first = 2 * OF_A_NODE as u64;
    assert_eq!(numbers(&all), (1..=first).collect::<Vec<_>>());
    assert_eq!(all.last(), Some(&Part::More));
    assert!(confirm(&there, fetched(&all).last().unwrap()));
    let all = answer(&there, &there).await;
    assert_eq!(numbers(&all), [first + 1, first + 2]);
    assert_ne!(all.last(), Some(&Part::More));
}

/// What came late is in the answer, and who has the answer has it.
#[tokio::test]
async fn an_answer_says_what_it_knows_of_late_files() {
    let there = there(2).await;
    let before = answer(&there, &there).await;
    let late = HandOver {
        complete_to_ms: 1005,
        ..handed(3, vec![segment(&there, 1..=1).await])
    };
    there.hand_over(late).await.unwrap();
    assert!(!confirm(&there, fetched(&before).last().unwrap()));
    let after = answer(&there, &there).await;
    assert_eq!(numbers(&after), [1, 1, 2, 3, 4]);
    assert!(confirm(&there, fetched(&after).last().unwrap()));
}

/// A segment may have a million records, and whoever takes them may be slow.
#[tokio::test(start_paused = true)]
async fn an_answer_ends_in_the_middle_of_a_segment() {
    let there = there(0).await;
    let segment = segment(&there, 1..=5000).await;
    hand_over(&there, 1, vec![segment]).await;
    let slow = |every| {
        let there = &there;
        async move {
            let (to, mut parts) = mpsc::channel(1);
            let mut all = Vec::new();
            let take = async {
                while let Some(part) = parts.recv().await {
                    tokio::time::sleep(Duration::from_secs(every)).await;
                    all.push(part);
                }
            };
            let give = async move { fetch(there, there, tenant(1), 0, false, &to).await.unwrap() };
            tokio::join!(give, take);
            all
        }
    };
    let mut all = Vec::new();
    for _ in 0..5 {
        let some = slow(59).await;
        all.extend(numbers(&some));
        assert!(confirm(&there, fetched(&some).last().unwrap()));
        let taken = numbers(&some).len();
        assert!(taken <= 3000, "{taken}");
        if some.last() != Some(&Part::More) {
            break;
        }
    }
    assert_eq!(all, (1..=5000).collect::<Vec<_>>());
}

/// Those that cannot be read, and take minutes to say so, do not keep the others back for good.
#[test]
fn every_node_is_first_now_and_then() {
    assert_eq!(begin_with(0, 7), 0);
    let first: Vec<_> = (0..40).map(|now_ms| begin_with(5, now_ms)).collect();
    assert_eq!(first.iter().step_by(2).max(), Some(&0));
    for node in 0..5 {
        assert!(first.contains(&node), "{node}: {first:?}");
    }
}

/// These, whatever is asked.
struct These(Vec<Told>);

impl Lists for These {
    async fn of(&self, _: OrgId) -> Result<Vec<Told>, NotTaken> {
        Ok(self.0.clone())
    }

    async fn pipeline(&self, _: OrgId) -> Result<PipelineOf, NotTaken> {
        Ok(PipelineOf {
            on: true,
            generation: 1,
            ..PipelineOf::default()
        })
    }
}

/// So that each has its turn, however many there are.
#[tokio::test(start_paused = true)]
async fn the_node_that_waits_longest_is_first() {
    let there = there(OF_A_NODE as u64).await;
    let one = there.of(tenant(1)).await.unwrap().remove(0);
    let of = |id: u64| Told {
        node: kiseki_common::ids::NodeId(id),
        confirmed_ms: 500 - id,
        ..one.clone()
    };
    let nodes = |all: &[Part]| -> Vec<u64> {
        let nodes = all.iter().filter_map(|part| match part {
            Part::Node { node, .. } => Some(node.0),
            _ => None,
        });
        nodes.collect()
    };
    let lists = These((1..=20).map(of).collect());
    let all = answer(&lists, &there).await;
    assert_eq!(nodes(&all), (13..=20).rev().collect::<Vec<_>>());
    assert_eq!(all.last(), Some(&Part::More));

    // A receiver that is slow gets an end after two minutes, and has something to confirm.
    let (to, mut parts) = mpsc::channel(1);
    let mut slow = Vec::new();
    let take = async {
        while let Some(part) = parts.recv().await {
            tokio::time::sleep(Duration::from_secs(50)).await;
            slow.push(part);
        }
    };
    let (lists, there) = (&lists, &there);
    let give = async move { fetch(lists, there, tenant(1), 0, false, &to).await.unwrap() };
    tokio::join!(give, take);
    assert_eq!((nodes(&slow), slow.last()), (vec![20], Some(&Part::More)));
    assert_eq!(fetched(&slow).len(), 2);
}
