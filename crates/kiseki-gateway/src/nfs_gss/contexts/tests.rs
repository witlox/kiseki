#![allow(clippy::unwrap_used)]

use std::collections::HashSet;

use proptest::prelude::*;

use super::super::tests::{client::Toy, ticket};
use super::*;

const NOW: u64 = 1_800_000_000;

fn held(who: &str, until: u64) -> Held {
    let (key, server) = (1, true);
    Held::new(ticket(who, until), Box::new(Toy { key, server }))
}

/// Contexts by a number.
struct There(Contexts);

impl There {
    fn make(&self, handle: u8, who: &str, now: u64) {
        self.0.made([handle; 16], held(who, NOW + 3600), now);
    }

    fn uses(&self, handle: u8, now: u64) {
        assert!(self.has(handle, now), "{handle}");
        self.0.is_used(&[handle; 16], now);
    }

    fn has(&self, handle: u8, now: u64) -> bool {
        self.0.get(&[handle; 16], now).is_some()
    }

    fn which(&self, now: u64) -> Vec<u8> {
        (0..50).filter(|handle| self.has(*handle, now)).collect()
    }

    /// The orders have what there is.
    fn is_sound(&self) {
        let all = lock(&self.0 .0);
        for kind in [&all.used, &all.unused] {
            let mut each: HashMap<_, BTreeSet<_>> = HashMap::new();
            for (handle, (held, at)) in &kind.held {
                let theirs = each.entry(Arc::clone(&held.name)).or_default();
                theirs.insert((*at, *handle));
            }
            let counts = each.iter().map(|(name, all)| (all.len(), Arc::clone(name)));
            assert_eq!(kind.counts, counts.collect());
            assert_eq!(kind.each, each);
        }
    }
}

#[test]
fn those_that_nobody_called_in_do_not_push_out_the_others() {
    let there = There(Contexts::new());
    for handle in 0..4 {
        there.make(handle, "alice", NOW);
        there.uses(handle, NOW);
    }
    for handle in 10..20 {
        there.make(handle, "alice", NOW + u64::from(handle));
    }
    assert_eq!(there.which(NOW + 20), [0, 1, 2, 3, 17, 18, 19]);
    // The tenant's places are full: whoever has the most gives one up.
    for (handle, who) in [(20, "bob"), (21, "carol"), (22, "dave"), (23, "erin")] {
        there.make(handle, who, NOW + u64::from(handle));
    }
    assert_eq!(there.which(NOW + 30), [0, 1, 2, 3, 18, 19, 20, 21, 22, 23]);
    there.is_sound();
}

#[test]
fn the_one_used_longest_ago_goes_first() {
    let there = There(Contexts::new());
    for handle in 0..4 {
        there.make(handle, "alice", NOW);
        there.uses(handle, NOW + u64::from(handle));
    }
    there.uses(0, NOW + 10);
    there.make(4, "alice", NOW + 11);
    there.uses(4, NOW + 11);
    assert_eq!(there.which(NOW + 12), [0, 2, 3, 4]);
    // Of whoever has the most, if all of the tenant's are taken.
    for (handle, who) in [
        (5, "bob"),
        (6, "bob"),
        (7, "carol"),
        (8, "dave"),
        (9, "erin"),
    ] {
        there.make(handle, who, NOW + 12);
        there.uses(handle, NOW + 12);
    }
    assert_eq!(there.which(NOW + 12), [0, 3, 4, 5, 6, 7, 8, 9]);
    there.is_sound();
}

/// Whoever calls waits for the lock, so one more takes no longer because there are many.
#[test]
fn one_more_costs_the_same_however_many_there_are() {
    let mut kind = Kind::new(Limits {
        of_a_tenant: 40_000,
        of_somebody: 10_000,
    });
    let mut add = |number: u32| {
        let mut handle = [0; 16];
        handle[..4].copy_from_slice(&number.to_be_bytes());
        let who = format!("user{}", number % 4);
        kind.add(handle, Arc::new(held(&who, NOW + 3600)), NOW);
    };
    (0..40_000).for_each(&mut add);
    // To look at all of them each time would take minutes in a test's build.
    let begin = std::time::Instant::now();
    for number in 40_000..80_000 {
        add(number);
        assert!(begin.elapsed().as_secs() < 20, "at {number}");
    }
    assert_eq!((kind.held.len(), kind.counts.len()), (40_000, 4));
}

#[test]
fn a_context_is_over_with_its_ticket_or_if_nobody_calls_in_it() {
    let there = There(Contexts::new());
    there.make(1, "alice", NOW);
    there.make(2, "alice", NOW);
    there.uses(2, NOW);
    assert!(there.has(1, NOW + 59) && !there.has(1, NOW + 60));
    assert!(there.has(2, NOW + 3599) && !there.has(2, NOW + 3600));
    // They are not kept either.
    there.make(3, "alice", NOW + 60);
    assert_eq!(lock(&there.0 .0).unused.held.len(), 1);
    there.0.made([4; 16], held("alice", NOW + 9999), NOW + 3600);
    assert!(lock(&there.0 .0).used.held.is_empty());
    there.0.end(&[4; 16]);
    assert_eq!(there.which(NOW + 3600), [0_u8; 0]);
    there.is_sound();
}

#[test]
fn what_was_shown_is_remembered_as_long_as_it_counts() {
    let there = Contexts::new();
    let shows = |what: u8, now| there.is_new([what; 32], NOW + 300, now);
    assert!(shows(1, NOW) && !shows(1, NOW) && !shows(1, NOW + 300));
    assert!(shows(1, NOW + 301), "it would not be taken any more");
    // No more than so many: the oldest is forgotten.
    let there = Contexts::new();
    let shows = |what: u8| there.is_new([what; 32], NOW + 300, NOW);
    assert!((0..5).all(shows));
    assert!(!shows(1) && !shows(4) && shows(0));
    assert!(lock(&there.0).shown.len() <= SHOWN && lock(&there.0).order.len() <= SHOWN);
}

proptest! {
    /// Against a plain memory of all numbers.
    #[test]
    fn a_number_counts_once_and_not_far_behind(
        steps in proptest::collection::vec((0_u32..3000, 0_u32..1100), 1..200)
    ) {
        let (mut numbers, mut had, mut end) = (Numbers::default(), HashSet::new(), 0_u32);
        for (ahead, behind) in steps {
            // Mostly near the end, where it is decided.
            let number = (end + ahead % 5 * ahead % 1500).saturating_sub(behind);
            let new = number + WINDOW >= end && had.insert(number);
            prop_assert_eq!(numbers.take(number), new, "{} of {}", number, end);
            end = end.max(number + 1);
        }
    }
}

#[test]
fn the_last_number_is_one_too() {
    let mut numbers = Numbers::default();
    assert!(numbers.take(0) && !numbers.take(0));
    assert!(numbers.take(NUMBERS - 1) && !numbers.take(NUMBERS - 1));
    assert!(!numbers.take(1) && numbers.take(NUMBERS - WINDOW));
    assert!(!numbers.take(NUMBERS - WINDOW - 1));
}
