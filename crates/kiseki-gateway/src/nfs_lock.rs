//! The byte ranges of one file that are locked (RFC 8881 §9).
//!
//! As POSIX has it: many may hold a range shared, one alone may hold it exclusively, and
//! what an owner locks or unlocks replaces what it held there.

use std::collections::HashSet;
use std::hash::Hash;

/// A range of bytes, the last one included.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Range {
    first: u64,
    last: u64,
}

impl Range {
    /// As it is on the wire, where a length of all ones means up to the end of the file.
    /// `None` if there is no such range (RFC 8881 §18.10.3).
    pub(crate) fn of(offset: u64, length: u64) -> Option<Self> {
        let last = match length {
            0 => return None,
            u64::MAX => u64::MAX,
            _ => offset.checked_add(length)? - 1,
        };
        let first = offset;
        Some(Self { first, last })
    }

    pub(crate) fn on_the_wire(self) -> (u64, u64) {
        match self.last {
            u64::MAX => (self.first, u64::MAX),
            last => (self.first, last - self.first + 1),
        }
    }

    fn meets(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }

    /// What is left of it without `cut`.
    fn without(self, cut: Self) -> impl Iterator<Item = Self> {
        let before = (self.first < cut.first).then(|| Self {
            first: self.first,
            last: self.last.min(cut.first - 1),
        });
        let after = (self.last > cut.last).then(|| Self {
            first: self.first.max(cut.last + 1),
            last: self.last,
        });
        before.into_iter().chain(after)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Held<O> {
    pub(crate) by: O,
    pub(crate) write: bool,
    pub(crate) range: Range,
}

/// What is locked of one file, by owners `O`.
#[derive(Debug)]
pub(crate) struct Locked<O>(Vec<Held<O>>);

impl<O> Default for Locked<O> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<O: Copy + Eq> Locked<O> {
    /// The locks of others that this one cannot be beside.
    pub(crate) fn in_the_way(
        &self,
        by: Option<O>,
        write: bool,
        range: Range,
    ) -> impl Iterator<Item = Held<O>> + '_ {
        let other = move |held: &Held<O>| {
            Some(held.by) != by && (write || held.write) && held.range.meets(range)
        };
        self.0.iter().copied().filter(other)
    }

    /// Whether there is one range more when `by` unlocks `range`.
    pub(crate) fn splits(&self, by: O, range: Range) -> bool {
        let inside = |held: &Held<O>| {
            held.by == by && held.range.first < range.first && range.last < held.range.last
        };
        self.0.iter().any(inside)
    }

    /// `by` has `range` from now on. The caller has asked whether something is
    /// [`Self::in_the_way`].
    pub(crate) fn lock(&mut self, by: O, write: bool, range: Range) {
        self.unlock(by, range);
        let mut range = range;
        // One range for those that touch, or a file read bit by bit has a lock for each.
        self.0.retain(|held| {
            let touch = held.range.last.checked_add(1) == Some(range.first)
                || range.last.checked_add(1) == Some(held.range.first);
            let one = held.by == by && held.write == write && touch;
            if one {
                range.first = range.first.min(held.range.first);
                range.last = range.last.max(held.range.last);
            }
            !one
        });
        self.0.push(Held { by, write, range });
    }

    pub(crate) fn unlock(&mut self, by: O, range: Range) {
        let mut left = Vec::with_capacity(self.0.len() + 1);
        for held in self.0.drain(..) {
            if held.by == by {
                let parts = held.range.without(range);
                left.extend(parts.map(|range| Held { range, ..held }));
            } else {
                left.push(held);
            }
        }
        self.0 = left;
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn has(&self, by: O) -> bool {
        self.0.iter().any(|held| held.by == by)
    }

    /// Everything that these hold.
    pub(crate) fn forget(&mut self, gone: &HashSet<O>)
    where
        O: Hash,
    {
        self.0.retain(|held| !gone.contains(&held.by));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use proptest::prelude::*;

    use super::*;

    fn range(offset: u64, length: u64) -> Range {
        Range::of(offset, length).unwrap()
    }

    #[test]
    fn a_range_is_what_the_protocol_says() {
        assert_eq!(Range::of(5, 0), None);
        assert_eq!(Range::of(2, u64::MAX - 1), None);
        for (offset, length) in [
            (0, 1),
            (7, 3),
            (1, u64::MAX - 1),
            (9, u64::MAX),
            (0, u64::MAX),
        ] {
            assert_eq!(range(offset, length).on_the_wire(), (offset, length));
        }
    }

    /// Every byte of the first 24 as one lock for it: what the table should say.
    type Bytes = [[Option<bool>; 24]; 3];

    proptest! {
        /// Whatever is locked and unlocked, each owner holds the bytes that it locked last
        /// and did not unlock, and nobody is let in beside an exclusive lock.
        #[test]
        fn a_table_of_ranges_is_one_of_bytes(
            steps in prop::collection::vec(
                (0..3_usize, 0..3_u8, 0..24_u64, 1..12_u64),
                0..40,
            ),
        ) {
            let mut locked = Locked::default();
            let mut bytes: Bytes = Default::default();
            for (by, what, offset, length) in steps {
                let length = if offset + length >= 24 { u64::MAX } else { length };
                let (what, asked) = (what.checked_sub(1).map(|w| w == 1), range(offset, length));
                let of = |n: usize| (n as u64).checked_sub(offset).is_some_and(|b| b < length);
                let free = what.is_none_or(|write| {
                    let taken = |o: usize, n: usize| bytes[o][n].is_some_and(|w| w || write);
                    !(0..3).any(|o| o != by && (0..24).any(|n| of(n) && taken(o, n)))
                });
                if let Some(write) = what {
                    prop_assert_eq!(locked.in_the_way(Some(by), write, asked).next().is_none(), free);
                }
                if !free {
                    continue;
                }
                let (ranges, splits) = (locked.len(), locked.splits(by, asked));
                if let Some(write) = what {
                    locked.lock(by, write, asked);
                } else {
                    locked.unlock(by, asked);
                    prop_assert_eq!(locked.len() > ranges, splits);
                }
                for n in (0..24).filter(|n| of(*n)) {
                    bytes[by][n] = what;
                }
                for (owner, holds) in bytes.iter().enumerate() {
                    prop_assert_eq!(locked.has(owner), holds.iter().any(Option::is_some));
                    for (n, byte) in holds.iter().enumerate() {
                        let here = range(n as u64, 1);
                        let mut held = locked.0.iter();
                        let held = held.find(|h| h.by == owner && h.range.meets(here));
                        prop_assert_eq!(held.map(|h| h.write), *byte);
                    }
                    // Not one range more than there have to be.
                    let starts = (0..24).filter(|n| {
                        holds[*n].is_some() && (*n == 0 || holds[n - 1] != holds[*n])
                    });
                    let ranges = locked.0.iter().filter(|h| h.by == owner);
                    prop_assert_eq!(ranges.count(), starts.count());
                }
            }
        }
    }
}
