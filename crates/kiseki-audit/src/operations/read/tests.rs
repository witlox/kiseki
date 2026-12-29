use std::sync::Mutex;

use super::super::ledger::tests::{handed, NODE, SPOOL};
use super::super::merge::round;
use super::super::recorder::Lost;
use super::super::segment::Head;
use super::super::ship::tests::There;
use super::super::ship::{store, Group as _};
use super::super::tests::{record, tenant};
use super::*;

/// Files `numbers` with a segment of two records each: 1 and 2, 3 and 4. The time of each
/// is its number and 1000.
async fn hand_over(there: &There, numbers: std::ops::RangeInclusive<u64>) {
    for number in numbers {
        let head = Head {
            node: NODE,
            tenant: tenant(1),
        };
        let records = [record(2 * number - 1), record(2 * number)];
        let (stored, bytes) = store(head, &records, 0).unwrap();
        there.put(stored.object, bytes).await.unwrap();
        there.hand_over(handed(number, vec![stored])).await.unwrap();
    }
}

impl Lists for There {
    async fn of(&self, tenant: OrgId) -> Result<Vec<Told>, NotTaken> {
        Ok(self.0.lock().unwrap().ledger.of(tenant))
    }

    async fn pipeline(&self, tenant: OrgId) -> Result<PipelineOf, NotTaken> {
        Ok(self.0.lock().unwrap().ledger.pipeline(tenant))
    }
}

async fn asked<L: Lists>(lists: &L, there: &There, question: Question) -> Vec<Part> {
    let (to, mut parts) = mpsc::channel(1);
    let mut all = Vec::new();
    let take = async {
        while let Some(part) = parts.recv().await {
            all.push(part);
        }
    };
    let give = async move { read(lists, there, question, &to).await.unwrap() };
    tokio::join!(give, take);
    all
}

const fn during(from_ms: u64, to_ms: u64) -> Question {
    Question {
        tenant: OrgId(uuid::Uuid::from_u128(1)),
        from_ms,
        to_ms,
    }
}

const NONE: [u64; 0] = [];
const ALWAYS: Question = during(0, u64::MAX);

/// The numbers of the records in `parts`.
fn numbers(parts: &[Part]) -> Vec<u64> {
    let records = parts.iter().filter_map(|part| match part {
        Part::Records(records) => Some(records),
        _ => None,
    });
    records.flatten().map(|r| r.sequence).collect()
}

#[tokio::test]
async fn the_records_of_a_time_are_given_in_order_and_once() {
    let there = There::default();
    hand_over(&there, 1..=5).await;
    let all = asked(&there, &there, ALWAYS).await;
    assert_eq!(numbers(&all), (1..=10).collect::<Vec<_>>());
    let Part::Node {
        node,
        complete_to_ms,
        ..
    } = &all[0]
    else {
        panic!("{:?}", all[0]);
    };
    assert_eq!((*node, *complete_to_ms), (NODE, 50));
    // The first time counts and the last one does not, also in the middle of a segment.
    let some = asked(&there, &there, during(1004, 1007)).await;
    assert_eq!(numbers(&some), [4, 5, 6]);
    assert_eq!(
        numbers(&asked(&there, &there, during(1010, 1011)).await),
        [10]
    );
    assert_eq!(
        numbers(&asked(&there, &there, during(1011, 2000)).await),
        NONE
    );
    assert_eq!(numbers(&asked(&there, &there, during(0, 1001)).await), NONE);
    // Another tenant has none, and is not told that there are any.
    let other = Question {
        tenant: tenant(2),
        ..ALWAYS
    };
    let other = asked(&there, &there, other).await;
    assert!(matches!(&other[..], [Part::Node { lost, .. }] if lost.is_empty()));
}

#[tokio::test]
async fn many_records_come_in_parts() {
    let there = There::default();
    let count = AT_ONCE as u64 + 1;
    let head = Head {
        node: NODE,
        tenant: tenant(1),
    };
    let records: Vec<_> = (1..=count).map(record).collect();
    let (stored, bytes) = store(head, &records, 0).unwrap();
    there.put(stored.object, bytes).await.unwrap();
    there.hand_over(handed(1, vec![stored])).await.unwrap();
    let all = asked(&there, &there, ALWAYS).await;
    assert_eq!(numbers(&all), (1..=count).collect::<Vec<_>>());
    assert_eq!(all.len(), 3);
}

/// Whoever asks for a time in which something is missing is told so.
#[tokio::test]
async fn what_is_missing_is_told() {
    let there = There::default();
    let mut file = handed(1, Vec::new());
    file.missing_ms = Some((3000, 4000));
    let tenant = tenant(1);
    file.lost.push(Lost {
        tenant,
        from_ms: 1000,
        to_ms: 2000,
        count: 7,
    });
    there.hand_over(file).await.unwrap();
    for (from, to, lost, missing) in [
        (0, u64::MAX, true, true),
        (0, 1000, false, false),
        (0, 1001, true, false),
        (1999, 3000, true, false),
        (2000, 3001, false, true),
        (3999, 5000, false, true),
        (4000, 5000, false, false),
    ] {
        let all = asked(&there, &there, during(from, to)).await;
        let told = Part::Node {
            node: NODE,
            complete_to_ms: 10,
            lost: if lost { vec![(1000, 2000, 7)] } else { vec![] },
            missing_ms: if missing { vec![(3000, 4000)] } else { vec![] },
            removed_before_ms: 0,
            confirmed_ms: None,
        };
        assert_eq!(all, [told], "{from} {to}");
    }
}

/// One segment that is gone, or that somebody changed, is told in its place, and the
/// others are given.
#[tokio::test]
async fn a_segment_that_cannot_be_read_is_told_in_its_place() {
    for gone in [true, false] {
        let there = There::default();
        hand_over(&there, 1..=3).await;
        {
            let mut state = there.0.lock().unwrap();
            let segments = &state.ledger.of(tenant(1))[0].segments;
            let (which, other) = (segments[1].object.0, segments[2].object.0);
            let another = state.objects[&other].clone();
            state.objects.remove(&which);
            if !gone {
                state.objects.insert(which, another);
            }
        }
        let all = asked(&there, &there, ALWAYS).await;
        assert_eq!(numbers(&all), [1, 2, 5, 6]);
        let Part::Unreadable {
            ended_ms, records, ..
        } = &all[2]
        else {
            panic!("{all:?}");
        };
        assert_eq!((*ended_ms, *records), ((1003, 1004), 2));
    }
}

/// An auditor who asks for what was removed is told so, also when it goes while they read.
#[tokio::test]
async fn what_was_removed_is_told() {
    let there = There::default();
    hand_over(&there, 1..=2).await;
    let old = there.of(tenant(1)).await.unwrap();
    let gone = old[0].segments[0];
    let horizon_ms = gone.ended_ms.1 + 1;
    let now = Told {
        horizon_ms,
        segments: old[0].segments[1..].to_vec(),
        ..old[0].clone()
    };
    there.delete(gone.object).await.unwrap();
    let lists = Then(Mutex::new(vec![vec![now.clone()], old]));
    let all = asked(&lists, &there, ALWAYS).await;
    let told = |all: &[Part]| match &all[0] {
        Part::Node {
            removed_before_ms, ..
        } => *removed_before_ms,
        other => panic!("{other:?}"),
    };
    assert_eq!((told(&all), numbers(&all)), (0, vec![3, 4]));
    assert!(matches!(&all[1], Part::Unreadable { why, .. } if why.contains("time was over")));
    let lists = Then(Mutex::new(vec![vec![now]]));
    let all = asked(&lists, &there, ALWAYS).await;
    assert_eq!((told(&all), numbers(&all)), (horizon_ms, vec![3, 4]));
}

/// These lists, the last one first.
struct Then(Mutex<Vec<Vec<Told>>>);

impl Lists for Then {
    async fn of(&self, _: OrgId) -> Result<Vec<Told>, NotTaken> {
        Ok(self.0.lock().unwrap().pop().unwrap())
    }

    async fn pipeline(&self, _: OrgId) -> Result<PipelineOf, NotTaken> {
        unreachable!("an auditor does not ask for it")
    }
}

/// Gives a list, and then segments are merged: what the list names is gone.
struct ThenMerged {
    there: There,
    first: Mutex<Option<Vec<Told>>>,
}

impl Lists for ThenMerged {
    async fn of(&self, tenant: OrgId) -> Result<Vec<Told>, NotTaken> {
        let first = self.first.lock().unwrap().take();
        match first {
            Some(old) => Ok(old),
            None => self.there.of(tenant).await,
        }
    }

    async fn pipeline(&self, _: OrgId) -> Result<PipelineOf, NotTaken> {
        unreachable!("an auditor does not ask for it")
    }
}

#[tokio::test]
async fn what_is_merged_meanwhile_is_given_once() {
    for before in [0, 1, 20] {
        let there = There::default();
        hand_over(&there, 1..=20).await;
        let mut old = there.of(tenant(1)).await.unwrap();
        // Those that were read before the merge are still there for the one who reads.
        let kept: Vec<_> = old[0].segments[..before.min(16)].to_vec();
        let bytes: Vec<_> = {
            let state = there.0.lock().unwrap();
            kept.iter()
                .map(|s| state.objects[&s.object.0].clone())
                .collect()
        };
        assert_eq!(round(NODE, &there, &there).await, Ok(1));
        for (stored, bytes) in kept.iter().zip(bytes) {
            there.put(stored.object, bytes).await.unwrap();
        }
        // The list may be older than files that came since.
        old[0].segments.truncate(18);
        let first = Mutex::new(Some(old));
        let lists = ThenMerged {
            there: there.clone(),
            first,
        };
        let all = asked(&lists, &there, ALWAYS).await;
        let to = if before == 20 { 36 } else { 40 };
        assert_eq!(numbers(&all), (1..=to).collect::<Vec<_>>(), "{before}");
        assert!(!all.iter().any(|p| matches!(p, Part::Unreadable { .. })));
    }
}

/// A request that was begun, and of which no segment has anything yet.
#[tokio::test]
async fn begun_requests_come_last() {
    let there = There::default();
    hand_over(&there, 1..=1).await;
    let begun = |n| Record {
        outcome: crate::operations::Outcome::Begun,
        ..record(n)
    };
    let refused = there.begun(NODE, SPOOL, vec![begun(3), begun(4)]).await;
    assert_eq!(refused.unwrap(), []);
    let all = asked(&there, &there, ALWAYS).await;
    assert_eq!(numbers(&all), [1, 2, 3, 4]);
    assert_eq!(
        numbers(&asked(&there, &there, during(1002, 1004)).await),
        [2, 3]
    );
}

/// Nobody takes the answer any more: it is not prepared to its end.
#[tokio::test]
async fn it_ends_with_the_one_who_asked() {
    let there = There::default();
    hand_over(&there, 1..=3).await;
    let (to, parts) = mpsc::channel(1);
    drop(parts);
    assert_eq!(read(&there, &there, ALWAYS, &to).await, Ok(()));
}
