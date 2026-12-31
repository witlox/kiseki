//! Which neighbours are quiet, and since when (`I-L13`; ADR-034 §4a).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use kiseki_common::ids::{NamespaceId, ShardId};
use kiseki_log::split_merge_kernel::{can_merge_adjacent_shards, combined_under_quarter_ceiling};

use super::merges::Against;
use crate::cluster_control::by_itself::SplitLimits;

/// The lower one first.
pub(crate) type Pair = (ShardId, ShardId);

/// Where the lower one begins, the upper one begins, and the upper one ends.
type Ranges = [[u8; 32]; 3];

/// One of the two.
#[derive(Clone, Copy, Debug)]
pub(super) struct One {
    pub(super) shard: ShardId,
    pub(super) start: [u8; 32],
    pub(super) end: [u8; 32],
    pub(super) rows: u64,
    pub(super) bytes: u64,
    /// The most that its log can be asked to take in a second. `None`: that is not known yet.
    pub(super) writes: Option<u64>,
    /// It is split or merged, takes the counts of another one, or is in maintenance.
    pub(super) is_busy: bool,
}

/// What two shards must be below together, four times over.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ceilings {
    pub(super) rows: u64,
    pub(super) bytes: u64,
    pub(super) writes: u64,
}

impl Ceilings {
    /// So that a quarter of each is `below_pct` of the limit from which on a shard is split.
    pub(super) fn of(limits: &SplitLimits, below_pct: u8, smaller: u64) -> Self {
        let of = |limit: u64| {
            let limit = u128::from(limit / smaller.max(1));
            u64::try_from(limit * u128::from(below_pct) / 25).unwrap_or(u64::MAX)
        };
        Self {
            rows: of(limits.objects),
            bytes: of(limits.bytes),
            writes: of(limits.writes),
        }
    }
}

/// Whether the two can be one shard, as things are now.
pub(super) fn is_quiet(lower: &One, upper: &One, ceilings: &Ceilings, leaves_enough: bool) -> bool {
    let writes = lower.writes.zip(upper.writes);
    can_merge_adjacent_shards(
        lower.end == upper.start,
        !lower.is_busy && !upper.is_busy,
        combined_under_quarter_ceiling(lower.rows, upper.rows, ceilings.rows),
        combined_under_quarter_ceiling(lower.bytes, upper.bytes, ceilings.bytes),
        writes.is_some_and(|(a, b)| combined_under_quarter_ceiling(a, b, ceilings.writes)),
        leaves_enough,
    )
}

#[derive(Clone, Copy, Debug)]
struct Since {
    ranges: Ranges,
    at: Instant,
    /// The control plane did not take a merge of them.
    refused: Option<Instant>,
    /// The nodes were asked about them, and this was against it.
    asked: Option<(Instant, Against)>,
    /// It was said that nothing comes of it.
    told: Option<Instant>,
}

/// A pair that has been quiet for long enough.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Due {
    pub(super) pair: Pair,
    pub(super) quiet: Duration,
    /// The control plane refused it a short time ago.
    pub(super) is_refused: bool,
    /// What was against it when the nodes were asked last.
    pub(super) last: Option<Against>,
}

/// Every node keeps this from what it sees: it is asked about the shards that it leads, and it
/// may be the next that decides.
#[derive(Debug)]
pub(crate) struct Quiet {
    of: HashMap<Pair, Since>,
    looked: Option<Instant>,
    /// After so long without a look, nothing is known of the time between.
    gap: Duration,
    /// So long a pair is left alone that the control plane has refused.
    behind: Duration,
    /// The shards that were there at the last look, and the namespaces in which one was split.
    known: Option<HashSet<ShardId>>,
    split: HashMap<NamespaceId, Instant>,
}

impl Quiet {
    pub(crate) fn new(gap: Duration, behind: Duration) -> Self {
        Self {
            of: HashMap::new(),
            looked: None,
            gap,
            behind,
            known: None,
            split: HashMap::new(),
        }
    }

    /// The shards that are there, each with its namespace and whether a split made it.
    pub(super) fn see(
        &mut self,
        shards: impl Iterator<Item = (NamespaceId, ShardId, bool)>,
        now: Instant,
    ) {
        let mut there = HashSet::new();
        for (namespace, shard, of_split) in shards {
            there.insert(shard);
            let is_new = self.known.as_ref().is_some_and(|k| !k.contains(&shard));
            if of_split && is_new {
                self.split.insert(namespace, now);
            }
        }
        self.known = Some(there);
    }

    /// Whether a shard of `namespace` was split less than `rest` ago, as far as this node saw.
    pub(super) fn was_split(&self, namespace: NamespaceId, rest: Duration, now: Instant) -> bool {
        let split = self.split.get(&namespace);
        split.is_some_and(|at| now.duration_since(*at) < rest)
    }

    /// `quiet` are all pairs that are quiet now.
    pub(super) fn look(&mut self, quiet: &HashMap<Pair, Ranges>, now: Instant) {
        if self.is_stale(now) {
            self.of.clear();
        }
        self.looked = Some(now);
        self.of
            .retain(|pair, since| quiet.get(pair) == Some(&since.ranges));
        for (pair, ranges) in quiet {
            self.of.entry(*pair).or_insert(Since {
                ranges: *ranges,
                at: now,
                refused: None,
                asked: None,
                told: None,
            });
        }
    }

    fn is_stale(&self, now: Instant) -> bool {
        self.looked
            .is_none_or(|at| now.duration_since(at) > self.gap)
    }

    /// The time begins anew for every pair with one of `shards`.
    pub(super) fn forget(&mut self, shards: impl Fn(ShardId) -> bool) {
        self.of
            .retain(|(lower, upper), _| !shards(*lower) && !shards(*upper));
    }

    /// For how long this node has seen the two quiet.
    pub(crate) fn since(&self, pair: Pair, now: Instant) -> Option<Duration> {
        let since = self.of.get(&pair).filter(|_| !self.is_stale(now));
        since.map(|since| now.duration_since(since.at))
    }

    /// The pairs that have been quiet for `after`: the one that has been for longest first, and
    /// then those about which the nodes were asked in vain, so that each has its turn.
    pub(super) fn due(&self, after: Duration, now: Instant) -> Vec<Due> {
        let mut due: Vec<_> = self.of.iter().collect();
        due.retain(|(pair, _)| self.since(**pair, now).is_some_and(|quiet| quiet >= after));
        due.sort_by_key(|(_, since)| (since.asked.map(|(at, _)| at), since.at, since.ranges));
        let due = due.into_iter().map(|(pair, since)| Due {
            pair: *pair,
            quiet: now.duration_since(since.at),
            is_refused: since
                .refused
                .is_some_and(|at| now.duration_since(at) < self.behind),
            last: since.asked.map(|(_, why)| why),
        });
        due.collect()
    }

    /// The nodes were asked about `pair`, and `why` was against it.
    pub(super) fn was_asked_about(&mut self, pair: Pair, why: Against, now: Instant) {
        if let Some(since) = self.of.get_mut(&pair) {
            since.asked = Some((now, why));
        }
    }

    pub(super) fn is_refused(&mut self, pair: Pair, now: Instant) {
        if let Some(since) = self.of.get_mut(&pair) {
            since.refused = Some(now);
        }
    }

    /// Whether it is to be said that nothing comes of `pair`: once in `every`.
    pub(super) fn is_to_tell(&mut self, pair: Pair, every: Duration, now: Instant) -> bool {
        let since = self.of.get_mut(&pair);
        since.is_some_and(|since| {
            let told = since.told.is_some_and(|at| now.duration_since(at) < every);
            if !told {
                since.told = Some(now);
            }
            !told
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const MINUTE: Duration = Duration::from_secs(60);

    type Set = fn(&mut One, u64);
    type Breaks = fn(&mut Quiet, Instant);

    fn sid(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn one(n: u8) -> One {
        One {
            shard: sid(n.into()),
            start: [n; 32],
            end: [n + 1; 32],
            rows: 0,
            bytes: 0,
            writes: Some(0),
            is_busy: false,
        }
    }

    /// `I-L13`: each limit is one of its own, and what is not known is not quiet.
    #[test]
    fn two_are_quiet_when_all_of_it_is_so() {
        let at = |pct| Ceilings::of(&SplitLimits::default(), pct, 1);
        let is = |lower: One, upper: One, pct| is_quiet(&lower, &upper, &at(pct), true);
        let (a, b) = (one(1), one(2));
        assert!(is(a, b, 25) && !is_quiet(&a, &b, &at(25), false));
        assert!(!is(b, a, 25) && !is(a, one(3), 25), "not neighbours");
        assert!(!is(a, b, 0), "0 is none");
        let limits = SplitLimits::default();
        let sets: [(Set, u64); 3] = [
            (|one, to| one.rows = to, limits.objects),
            (|one, to| one.bytes = to, limits.bytes),
            (|one, to| one.writes = Some(to), limits.writes),
        ];
        for (set, limit) in sets {
            for (pct, part) in [(25, limit / 4), (50, limit / 2)] {
                let (mut a, mut b) = (a, b);
                set(&mut a, part / 2);
                set(&mut b, part - part / 2 - 1);
                assert!(is(a, b, pct));
                set(&mut b, part - part / 2);
                assert!(!is(a, b, pct));
            }
        }
        for n in [0, 1] {
            let mut two = [a, b];
            two[n].is_busy = true;
            assert!(!is(two[0], two[1], 25));
            two = [a, b];
            two[n].writes = None;
            assert!(!is(two[0], two[1], 25));
        }
    }

    fn quiet() -> Quiet {
        Quiet::new(MINUTE * 3, HOUR)
    }

    fn seen(pairs: &[(u128, u128)]) -> HashMap<Pair, Ranges> {
        let ranges = |n: u128| [n, n + 1, n + 2].map(|n| [u8::try_from(n).unwrap(); 32]);
        let pairs = pairs.iter();
        pairs
            .map(|(a, b)| ((sid(*a), sid(*b)), ranges(*a)))
            .collect()
    }

    fn due(quiet: &Quiet, now: Instant) -> Vec<Pair> {
        let due = quiet.due(HOUR, now).into_iter();
        due.map(|due| due.pair).collect()
    }

    /// Looks each minute from minute `from` to `to`.
    fn looks(quiet: &mut Quiet, pairs: &[(u128, u128)], start: Instant, from: u32, to: u32) {
        for n in from..=to {
            quiet.look(&seen(pairs), start + MINUTE * n);
        }
    }

    #[test]
    fn a_pair_is_due_after_the_whole_time_without_a_gap() {
        let start = Instant::now();
        let pair = (sid(1), sid(2));
        let mut whole = quiet();
        looks(&mut whole, &[(1, 2)], start, 0, 59);
        assert_eq!(due(&whole, start + MINUTE * 59), []);
        looks(&mut whole, &[(1, 2)], start, 60, 60);
        assert_eq!(due(&whole, start + HOUR), [pair]);
        // Nobody has looked since.
        assert_eq!(due(&whole, start + HOUR + MINUTE * 4), []);
        assert_eq!(whole.since(pair, start + HOUR + MINUTE * 4), None);

        let breaks: [(&str, Breaks); 5] = [
            ("not quiet once", |q, at| {
                q.look(&seen(&[]), at + MINUTE * 31);
            }),
            ("another range", |q, at| {
                let mut other = seen(&[(1, 2)]);
                for ranges in other.values_mut() {
                    ranges[2] = [9; 32];
                }
                q.look(&other, at + MINUTE * 31);
            }),
            ("not looked for four minutes", |_, _| {}),
            ("the lower one was reserved", |q, _| {
                q.forget(|shard| shard == sid(1));
            }),
            ("the upper one was reserved", |q, _| {
                q.forget(|shard| shard == sid(2));
            }),
        ];
        for (what, breaks) in breaks {
            let mut quiet = quiet();
            looks(&mut quiet, &[(1, 2)], start, 0, 30);
            breaks(&mut quiet, start);
            looks(&mut quiet, &[(1, 2)], start, 34, 60);
            assert_eq!(due(&quiet, start + HOUR), [], "{what}");
            looks(&mut quiet, &[(1, 2)], start, 61, 94);
            assert_eq!(due(&quiet, start + MINUTE * 94), [pair], "{what}");
        }
        // Three minutes are no gap, and another shard is no matter.
        let mut same = quiet();
        looks(&mut same, &[(1, 2)], start, 0, 30);
        same.forget(|shard| shard == sid(3));
        looks(&mut same, &[(1, 2)], start, 33, 60);
        assert_eq!(due(&same, start + HOUR), [pair]);
    }

    #[test]
    fn the_longest_first_and_then_the_lowest_keys_and_who_was_asked_about_last() {
        let start = Instant::now();
        let mut quiet = quiet();
        looks(&mut quiet, &[(5, 6)], start, 0, 0);
        looks(&mut quiet, &[(5, 6), (3, 4), (1, 2)], start, 1, 61);
        let (one, three, five) = ((sid(1), sid(2)), (sid(3), sid(4)), (sid(5), sid(6)));
        let at = |minutes: u32| start + MINUTE * minutes;
        assert_eq!(due(&quiet, at(61)), [five, one, three]);
        quiet.was_asked_about(five, Against::Node, at(61));
        assert_eq!(due(&quiet, at(61)), [one, three, five]);
        quiet.was_asked_about(one, Against::Leader, at(62));
        assert_eq!(due(&quiet, at(62)), [three, five, one]);
        let last = quiet.due(HOUR, at(62)).into_iter().map(|due| due.last);
        let last: Vec<_> = last.collect();
        assert_eq!(last, [None, Some(Against::Node), Some(Against::Leader)]);
        quiet.is_refused(three, at(62));
        let refused = |quiet: &Quiet, minutes| {
            let due = quiet.due(HOUR, at(minutes)).into_iter();
            due.map(|due| due.is_refused).collect::<Vec<_>>()
        };
        assert_eq!(refused(&quiet, 62), [true, false, false]);
        looks(&mut quiet, &[(5, 6), (3, 4), (1, 2)], start, 62, 122);
        assert_eq!(refused(&quiet, 121), [true, false, false]);
        assert_eq!(refused(&quiet, 122), [false; 3], "after an hour");
    }

    #[test]
    fn it_is_told_once_in_a_while() {
        let start = Instant::now();
        let mut quiet = quiet();
        looks(&mut quiet, &[(1, 2)], start, 0, 0);
        let pair = (sid(1), sid(2));
        let tells = [0, 1, 59, 60, 61].map(|n| quiet.is_to_tell(pair, HOUR, start + MINUTE * n));
        assert_eq!(tells, [true, false, false, true, false]);
        assert!(!quiet.is_to_tell((sid(2), sid(3)), HOUR, start));
    }

    /// What was there when the node started says nothing about when it was split.
    #[test]
    fn a_namespace_rests_after_a_split() {
        let start = Instant::now();
        let (ours, other) = [1, 2].map(|n| NamespaceId(uuid::Uuid::from_u128(n))).into();
        let mut quiet = quiet();
        let there = [(ours, sid(1), false), (ours, sid(2), true)];
        quiet.see(there.into_iter(), start);
        assert!(!quiet.was_split(ours, HOUR, start));
        // One that a new namespace comes with was not split either.
        let more = [(other, sid(3), false), (ours, sid(4), true)];
        quiet.see(there.into_iter().chain(more), start + MINUTE);
        quiet.see(there.into_iter().chain(more), start + MINUTE * 2);
        assert!(quiet.was_split(ours, HOUR, start + MINUTE * 60));
        assert!(!quiet.was_split(ours, HOUR, start + MINUTE * 61));
        assert!(!quiet.was_split(other, HOUR, start + MINUTE));
    }
}
