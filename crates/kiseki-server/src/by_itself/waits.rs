//! How long a shard is left alone after a split (`I-SF4`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use kiseki_common::ids::ShardId;
use kiseki_control::shard_topology_kernel::next_placement_backoff_secs;

const SHORTEST_SECS: u64 = 2 * 3600;
const LONGEST_SECS: u64 = 24 * 3600;

/// What the control plane says about splits, at one moment.
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// The shards of the maps, each with the one that it was split from.
    pub(super) mapped: HashMap<ShardId, Option<ShardId>>,
    /// The splits that are reserved: the new shard, and the one that is split.
    pub(super) reserved: BTreeMap<uuid::Uuid, ShardId>,
}

#[derive(Clone, Copy, Debug)]
struct Wait {
    secs: u64,
    since: Instant,
    /// Whatever the next split would be for, and not only for a busy log.
    all: bool,
}

/// Every node keeps this from what it sees, so that the next leader knows it.
#[derive(Debug)]
pub(super) struct Waits {
    of: HashMap<ShardId, Wait>,
    known: HashSet<ShardId>,
    reserved: BTreeMap<uuid::Uuid, ShardId>,
    /// How many seconds of a wait are one of the clock. More than one in tests only.
    faster: u32,
}

impl Waits {
    /// What is there already when a node starts says nothing about when it was made.
    pub(super) fn new(seen: Seen, faster: u32) -> Self {
        Self {
            of: HashMap::new(),
            known: seen.mapped.into_keys().collect(),
            reserved: seen.reserved,
            faster,
        }
    }

    /// This node has reserved a split of `shard` into `new`, or may have. It can be given up
    /// before the next look, which would then not see that there was one.
    pub(super) fn asked(&mut self, new: ShardId, shard: ShardId) {
        self.reserved.insert(new.0, shard);
    }

    pub(super) fn look(&mut self, seen: Seen, now: Instant) {
        for (new, from) in &seen.mapped {
            if let (false, Some(from)) = (self.known.contains(new), from) {
                let wait = self.next(*from, now, false);
                self.of.insert(*from, wait);
                self.of.insert(*new, wait);
            }
        }
        for (new, from) in std::mem::replace(&mut self.reserved, seen.reserved) {
            let made = seen.mapped.contains_key(&ShardId(new));
            if !made && !self.reserved.contains_key(&new) {
                let wait = self.next(from, now, true);
                self.of.insert(from, wait);
            }
        }
        self.known = seen.mapped.into_keys().collect();
        let (known, faster) = (&self.known, self.faster);
        self.of
            .retain(|shard, wait| known.contains(shard) && !is_forgotten(wait, faster, now));
    }

    /// Whether `shard` is left alone: for a busy log, and for everything.
    pub(super) fn waits(&self, shard: ShardId, now: Instant) -> (bool, bool) {
        let wait = self.of.get(&shard);
        let wait = wait.filter(|w| now.duration_since(w.since) < lasts(w, self.faster));
        (wait.is_some(), wait.is_some_and(|w| w.all))
    }

    /// The wait after one more split of `shard`.
    fn next(&self, shard: ShardId, now: Instant, all: bool) -> Wait {
        let last = self.of.get(&shard);
        let last = last.filter(|w| !is_forgotten(w, self.faster, now));
        let secs = last.map_or(0, |w| w.secs);
        let secs = next_placement_backoff_secs(secs, SHORTEST_SECS, LONGEST_SECS);
        let since = now;
        Wait { secs, since, all }
    }
}

fn lasts(wait: &Wait, faster: u32) -> Duration {
    Duration::from_secs(wait.secs) / faster.max(1)
}

/// The shard was left alone for as long again: the next wait is the shortest one.
fn is_forgotten(wait: &Wait, faster: u32, now: Instant) -> bool {
    now.duration_since(wait.since) >= lasts(wait, faster) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn shard(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn seen(mapped: &[(u128, Option<u128>)], reserved: &[(u128, u128)]) -> Seen {
        let mapped = mapped.iter().map(|(s, from)| (shard(*s), from.map(shard)));
        let reserved = reserved
            .iter()
            .map(|(new, from)| (shard(*new).0, shard(*from)));
        Seen {
            mapped: mapped.collect(),
            reserved: reserved.collect(),
        }
    }

    #[test]
    fn both_halves_wait_and_each_time_twice_as_long() {
        let start = Instant::now();
        let mut waits = Waits::new(seen(&[(1, None), (7, Some(1))], &[]), 1);
        assert_eq!(waits.waits(shard(7), start), (false, false), "from before");
        waits.look(seen(&[(1, None), (7, Some(1))], &[(2, 1)]), start);
        assert_eq!(waits.waits(shard(1), start), (false, false));
        let two = [(1, None), (7, Some(1)), (2, Some(1))];
        waits.look(seen(&two, &[]), start);
        for half in [1, 2] {
            let at = |hours: u32| waits.waits(shard(half), start + HOUR * hours);
            assert_eq!((at(1), at(2)), ((true, false), (false, false)));
        }
        assert_eq!(waits.waits(shard(7), start), (false, false));
        // Again after 3 hours: 4 this time, for the two that it is about.
        let again = start + HOUR * 3;
        let three = [(1, None), (7, Some(1)), (2, Some(1)), (3, Some(2))];
        waits.look(seen(&three, &[]), again);
        assert!(waits.waits(shard(3), again + HOUR * 3).0);
        assert!(!waits.waits(shard(3), again + HOUR * 4).0);
        assert!(!waits.waits(shard(1), again).0);
        // Left alone for as long again: the shortest one.
        let later = again + HOUR * 8;
        waits.look(seen(&three, &[]), later);
        let four = [
            (1, None),
            (7, Some(1)),
            (2, Some(1)),
            (3, Some(2)),
            (4, Some(3)),
        ];
        waits.look(seen(&four, &[]), later);
        assert!(!waits.waits(shard(3), later + HOUR * 2).0);
    }

    /// Each try uses up an id, so nothing is tried again at once.
    #[test]
    fn after_a_split_that_was_given_up_a_shard_waits_for_everything() {
        let now = Instant::now();
        let mut waits = Waits::new(seen(&[(1, None)], &[(2, 1)]), 1);
        waits.look(seen(&[(1, None)], &[(2, 1)]), now);
        assert_eq!(waits.waits(shard(1), now), (false, false));
        waits.look(seen(&[(1, None)], &[]), now);
        assert_eq!(waits.waits(shard(1), now), (true, true));
        waits.look(seen(&[(1, None)], &[]), now);
        assert_eq!(waits.waits(shard(1), now + HOUR), (true, true));
        assert_eq!(waits.waits(shard(1), now + HOUR * 2), (false, false));
        // What is gone from the maps is not kept.
        waits.look(seen(&[], &[]), now);
        assert!(waits.of.is_empty());
    }

    /// It was over between two looks.
    #[test]
    fn a_split_that_was_never_seen_counts() {
        let now = Instant::now();
        let mut waits = Waits::new(seen(&[(1, None), (5, None)], &[]), 1);
        waits.asked(shard(2), shard(1));
        waits.asked(shard(6), shard(5));
        waits.look(seen(&[(1, None), (5, None), (6, Some(5))], &[]), now);
        assert_eq!(waits.waits(shard(1), now), (true, true));
        assert_eq!(waits.waits(shard(5), now), (true, false));
    }

    #[test]
    fn a_day_is_the_longest() {
        let mut now = Instant::now();
        let mut waits = Waits::new(seen(&[(1, None)], &[]), 1);
        for n in 2..9 {
            waits.look(seen(&[(1, None)], &[(n, 1)]), now);
            waits.look(seen(&[(1, None)], &[]), now);
            now += HOUR;
        }
        assert_eq!(waits.of[&shard(1)].secs, LONGEST_SECS);
    }
}
