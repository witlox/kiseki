use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::*;
use crate::operations::ledger::{PipelineOf, Told};
use crate::operations::ship::tests::There;
use crate::operations::tests::tenant;
use crate::raft::EventTold;

/// A stream of so many events, of which the receiver has some.
struct Stream {
    on: bool,
    confirmed: u64,
    last: u64,
    asked: Mutex<Vec<(Option<u64>, usize)>>,
    /// Somebody turns it off and on all the time: the number is a new one with each question.
    turned: AtomicU64,
}

const fn stream(confirmed: u64, last: u64) -> Stream {
    Stream {
        on: true,
        confirmed,
        last,
        asked: Mutex::new(Vec::new()),
        turned: AtomicU64::new(4),
    }
}

impl Lists for Stream {
    async fn of(&self, _: OrgId) -> Result<Vec<Told>, NotTaken> {
        Ok(Vec::new())
    }

    async fn pipeline(&self, _: OrgId) -> Result<PipelineOf, NotTaken> {
        Ok(PipelineOf {
            on: self.on,
            generation: self.turned.fetch_add(1, Ordering::Relaxed),
            ..PipelineOf::default()
        })
    }
}

impl Streams for Stream {
    async fn events(
        &self,
        _: OrgId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<EventsTold, NotTaken> {
        self.asked.lock().unwrap().push((after, limit));
        let from = after.unwrap_or(self.confirmed) + 1;
        let event = |sequence| EventTold {
            sequence,
            at_ms: 0,
            kind: String::new(),
            actor: String::new(),
            description: String::new(),
        };
        Ok(EventsTold {
            events: (from..=self.last).take(limit).map(event).collect(),
            confirmed: self.confirmed,
            first: 1,
            last: self.last,
            removed_before_ms: 7,
        })
    }
}

/// Everything, with a reader that takes so long for each part. And whether there is more.
async fn given(stream: &Stream, each: Duration) -> (Vec<Part>, bool) {
    let (to, mut parts) = mpsc::channel(1);
    let mut all = Vec::new();
    let take = async {
        while let Some(part) = parts.recv().await {
            tokio::time::sleep(each).await;
            all.push(part);
        }
    };
    let give = async move { events(stream, tenant(1), &to).await.unwrap() };
    let (is_more, ()) = tokio::join!(give, take);
    (all, is_more)
}

fn numbers(parts: &[Part]) -> Vec<u64> {
    let events = parts.iter().filter_map(|part| match part {
        Part::Told(events) => Some(events),
        _ => None,
    });
    events.flatten().map(|e| e.sequence).collect()
}

/// After each part the receiver hears what it can confirm.
#[tokio::test]
async fn an_answer_has_every_event_that_was_not_confirmed() {
    let stream = stream(3, 2100);
    let (all, is_more) = given(&stream, Duration::ZERO).await;
    assert!(!is_more);
    let head = Part::Events {
        confirmed: 3,
        first: 1,
        removed_before_ms: 7,
    };
    assert_eq!(all[0], head);
    assert_eq!(numbers(&all), (4..=2100).collect::<Vec<_>>());
    let mut seen = 0;
    for part in &all {
        match part {
            Part::Told(events) => seen = events.last().unwrap().sequence,
            Part::ToldTo { generation, last } => assert_eq!((*generation, *last), (4, seen)),
            _ => {}
        }
    }
    let to = |last| Part::ToldTo {
        generation: 4,
        last,
    };
    assert_eq!(all.last(), Some(&to(2100)));
    assert!(all.contains(&to(1003)));
}

/// Without news there is the head alone, and nothing to confirm.
#[tokio::test]
async fn an_answer_without_news_has_nothing_to_confirm() {
    let (all, is_more) = given(&stream(5, 5), Duration::ZERO).await;
    assert_eq!((all.len(), is_more), (1, false));
    let off = Stream {
        on: false,
        ..stream(0, 1)
    };
    let (to, _parts) = mpsc::channel(9);
    let refused = events(&off, tenant(1), &to).await;
    assert_eq!(refused, Err(NoAnswer::NoPipeline));
    assert!(off.asked.lock().unwrap().is_empty());
}

/// The records of operations have their turn, however many events there are and however slow the line is.
#[tokio::test(start_paused = true)]
async fn events_leave_room_for_the_records() {
    let (all, is_more) = given(&stream(0, 10_001), Duration::ZERO).await;
    assert_eq!((numbers(&all).len(), is_more), (10_000, true));
    let (all, is_more) = given(&stream(0, 10_000), Duration::ZERO).await;
    assert_eq!((numbers(&all).len(), is_more), (10_000, false));
    let (all, is_more) = given(&stream(0, 9000), Duration::from_secs(10)).await;
    let given = numbers(&all).len();
    assert!(is_more && (1000..=3000).contains(&given), "{given}");
}

/// `receive once` goes by it: there is more, whichever of the two it is of.
#[tokio::test]
async fn whoever_gets_a_part_of_the_events_hears_that_there_is_more() {
    for (events, with_events, is_more) in [
        (10_001, true, true),
        (10_000, true, false),
        (10_001, false, false),
    ] {
        let (to, mut parts) = mpsc::channel(1);
        let mut all = Vec::new();
        let take = async {
            while let Some(part) = parts.recv().await {
                all.push(part);
            }
        };
        let (stream, there) = (stream(0, events), There::default());
        let give = async move {
            let given = answer(&stream, &there, tenant(1), with_events, 0, &to);
            given.await.unwrap();
        };
        tokio::join!(give, take);
        assert_eq!(all.last() == Some(&Part::More), is_more);
        assert_eq!(numbers(&all).is_empty(), !with_events);
    }
}

/// Nobody is asked for more when nobody takes it.
#[tokio::test]
async fn it_ends_when_nobody_takes_it() {
    let stream = stream(0, 9000);
    let (to, parts) = mpsc::channel(1);
    drop(parts);
    assert_eq!(events(&stream, tenant(1), &to).await, Ok(false));
    assert_eq!(*stream.asked.lock().unwrap(), [(None, EVENTS_AT_ONCE)]);
}
