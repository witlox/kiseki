//! How long records of operations are kept, and how much of a node's capacity they may take
//! (ADR-009 §3).

use serde::{Deserialize, Serialize};

/// A day.
pub const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// So many millionths are all.
pub const ALL_PPM: u64 = 1_000_000;

/// One limit, and those that were in force before: a lower one counts only for records that
/// are made after it was set. Otherwise whoever may set it could remove the record of what
/// they have just done.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Since(Vec<(u64, u64)>);

impl Since {
    pub(super) fn begin(value: u64) -> Self {
        Self(vec![(0, value)])
    }

    /// For a record made at `made_ms`: what was in force then, or a higher one set since.
    /// Each is lower than those before it, so what was in force then is the highest.
    pub(super) fn of(&self, made_ms: u64) -> u64 {
        let then = self.0.iter().rev().find(|(since, _)| *since <= made_ms);
        let first = self.0.first();
        then.or(first).map_or(u64::MAX, |(_, value)| *value)
    }

    pub(super) fn set(&mut self, at_ms: u64, value: u64) {
        // The clock of one leader may be behind that of the one before.
        let mut since = self.0.last().map_or(0, |(last, _)| at_ms.max(*last));
        while let Some((from, before)) = self.0.last().copied() {
            if before > value {
                break;
            }
            // A higher one counts for older records too.
            since = from;
            self.0.pop();
        }
        self.0.push((since, value));
    }

    pub(super) fn now(&self) -> u64 {
        self.0.last().map_or(u64::MAX, |(_, value)| *value)
    }
}

/// What somebody sets. What is `None` stays as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetLimits {
    /// So long is a record kept.
    pub kept_ms: Option<u64>,
    /// So many millionths of the node's capacity may its records take.
    pub share_ppm: Option<u64>,
}

impl SetLimits {
    /// The owner's defaults: 30 days, or 1%.
    pub const DEFAULT: Self = Self {
        kept_ms: Some(30 * DAY_MS),
        share_ppm: Some(ALL_PPM / 100),
    };

    /// None is below a day, or a thousandth, nor above a tenth, which nothing may take.
    #[must_use]
    pub fn are_admitted(&self) -> bool {
        self.kept_ms.is_none_or(|ms| ms >= DAY_MS)
            && self
                .share_ppm
                .is_none_or(|ppm| (ALL_PPM / 1000..=ALL_PPM / 10).contains(&ppm))
    }
}

/// The limits for the records of a node, or of all that have none of their own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    kept_ms: Since,
    share_ppm: Since,
}

/// What a node has of its own. The cluster's count for the rest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnLimits {
    kept_ms: Option<Since>,
    share_ppm: Option<Since>,
}

impl OwnLimits {
    /// Count from `at_ms` on. What was in force before counts for what is there.
    pub fn set(&mut self, cluster: &Limits, at_ms: u64, to: SetLimits) {
        let own = |own: &mut Option<Since>, cluster: &Since, to: Option<u64>| {
            if let Some(value) = to {
                let own = own.get_or_insert_with(|| cluster.clone());
                own.set(at_ms, value);
            }
        };
        own(&mut self.kept_ms, &cluster.kept_ms, to.kept_ms);
        own(&mut self.share_ppm, &cluster.share_ppm, to.share_ppm);
    }

    /// With those of the cluster for the rest.
    #[must_use]
    pub fn or(&self, cluster: &Limits) -> Limits {
        let own = |own: &Option<Since>, cluster: &Since| own.as_ref().unwrap_or(cluster).clone();
        Limits {
            kept_ms: own(&self.kept_ms, &cluster.kept_ms),
            share_ppm: own(&self.share_ppm, &cluster.share_ppm),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        let of = |value: Option<u64>| Since::begin(value.unwrap_or(u64::MAX));
        Self {
            kept_ms: of(SetLimits::DEFAULT.kept_ms),
            share_ppm: of(SetLimits::DEFAULT.share_ppm),
        }
    }
}

impl Limits {
    /// Count from `at_ms` on.
    pub fn set(&mut self, at_ms: u64, to: SetLimits) {
        if let Some(ms) = to.kept_ms {
            self.kept_ms.set(at_ms, ms);
        }
        if let Some(ppm) = to.share_ppm {
            self.share_ppm.set(at_ms, ppm);
        }
    }

    /// So long is a record kept that was made at `made_ms`.
    #[must_use]
    pub fn kept_ms(&self, made_ms: u64) -> u64 {
        self.kept_ms.of(made_ms)
    }

    /// So much may be there for one that was made at `made_ms` to stay, of `capacity`.
    #[must_use]
    pub fn share(&self, made_ms: u64, capacity: u64) -> u64 {
        let share = u128::from(self.share_ppm.of(made_ms)) * u128::from(capacity);
        u64::try_from(share / u128::from(ALL_PPM)).unwrap_or(u64::MAX)
    }

    /// Those for records that are made now.
    #[must_use]
    pub fn now(&self) -> SetLimits {
        SetLimits {
            kept_ms: Some(self.kept_ms.now()),
            share_ppm: Some(self.share_ppm.now()),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Whoever may set a limit cannot remove the record of what they have just done.
    #[test]
    fn a_lower_limit_counts_for_later_records_only() {
        let mut limits = Limits::default();
        let days = |n| SetLimits {
            kept_ms: Some(n * DAY_MS),
            share_ppm: None,
        };
        limits.set(100, days(2));
        assert_eq!(limits.kept_ms(99), 30 * DAY_MS);
        assert_eq!(limits.kept_ms(100), 2 * DAY_MS);
        limits.set(200, days(10));
        for (made, kept) in [(99, 30), (100, 10), (200, 10)] {
            assert_eq!(limits.kept_ms(made), kept * DAY_MS, "made at {made}");
        }
        limits.set(300, days(40));
        assert_eq!(limits.kept_ms(0), 40 * DAY_MS);
        assert_eq!(limits, {
            let mut one = Limits::default();
            one.set(5, days(40));
            one
        });
        assert_eq!(limits.now().share_ppm, Some(10_000));
    }

    #[test]
    fn a_limit_has_a_floor_and_a_ceiling() {
        let set = |kept_ms, share_ppm| SetLimits { kept_ms, share_ppm };
        assert!(SetLimits::DEFAULT.are_admitted());
        assert!(set(Some(DAY_MS), Some(1000)).are_admitted());
        assert!(set(None, Some(100_000)).are_admitted());
        for refused in [
            set(Some(DAY_MS - 1), None),
            set(None, Some(999)),
            set(None, Some(100_001)),
        ] {
            assert!(!refused.are_admitted(), "{refused:?}");
        }
    }

    #[test]
    fn a_share_of_any_capacity_fits() {
        let limits = Limits::default();
        assert_eq!(limits.share(0, 1_000), 10);
        assert_eq!(limits.share(0, u64::MAX), u64::MAX / 100);
    }

    proptest! {
        /// As if each limit was looked up in the list of all that were ever set.
        #[test]
        fn a_record_has_the_highest_limit_since_it_was_made(
            sets in prop::collection::vec((0u64..50, 1u64..20), 0..12),
            made in 0u64..60,
        ) {
            let mut sets = sets;
            sets.sort_by_key(|(at, _)| *at);
            let mut since = Since::begin(10);
            let mut all = vec![(0, 10)];
            for (at, value) in sets {
                since.set(at, value);
                all.push((at, value));
            }
            let then = all.iter().rposition(|(at, _)| *at <= made).unwrap();
            let highest = all[then..].iter().map(|(_, value)| *value).max().unwrap();
            prop_assert_eq!(since.of(made), highest);
            prop_assert!(since.0.windows(2).all(|w| w[0].1 > w[1].1));
        }
    }
}
