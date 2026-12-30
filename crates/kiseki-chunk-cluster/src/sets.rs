//! Which fragments of a chunk belong together (I-L5).
//!
//! Content that is stored again after a rotation of the system key has the
//! same chunk id and another ciphertext. Then nodes can have fragments of
//! both, or some nodes of one and some of the other. A chunk is made of the
//! fragments of one [`FragmentSet`], so whoever counts, reads or copies
//! fragments does it for one set.

use kiseki_chunk::{FragmentSet, StoredSet};

/// The set of which most nodes have their fragment, and which nodes do.
/// `held` has what each node has. Of two that are as complete, all who ask
/// the same nodes take the one under the later key: while a chunk is sealed
/// again the other one is about to go (ADR-003 Rev 3).
pub(crate) fn most_complete(held: &[Vec<StoredSet>]) -> Option<(FragmentSet, Vec<bool>)> {
    let has = |set: FragmentSet| {
        let one = move |sets: &Vec<StoredSet>| sets.iter().any(|s| s.set == set);
        held.iter().map(one)
    };
    let best = held.iter().flatten();
    let best = best.max_by_key(|s| (has(s.set).filter(|has| *has).count(), **s))?;
    Some((best.set, has(best.set).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_is_judged_by_its_own_fragments() {
        let of = |tag| StoredSet {
            epoch: 1,
            set: [tag; 16],
        };
        let (a, b, c) = (of(1), of(2), of(3));
        assert_eq!(most_complete(&[]), None);
        assert_eq!(most_complete(&[vec![], vec![]]), None);
        let held = [vec![a, b], vec![], vec![a], vec![a, c], vec![b]];
        let has_a = vec![true, false, true, true, false];
        assert_eq!(most_complete(&held), Some((a.set, has_a)));
        let as_complete = [vec![a], vec![b, a], vec![b]];
        let has_b = vec![false, true, true];
        assert_eq!(most_complete(&as_complete), Some((b.set, has_b)));
    }

    /// Otherwise a node that comes in while a chunk is sealed again gets the
    /// set that is about to go, about every second time.
    #[test]
    fn of_two_that_are_as_complete_the_later_one_is_taken() {
        let new = StoredSet {
            epoch: 3,
            set: [1; 16],
        };
        let old = StoredSet {
            epoch: 2,
            set: [9; 16],
        };
        let held = [vec![old, new], vec![new, old]];
        assert_eq!(most_complete(&held), Some((new.set, vec![true, true])));
        // What can be read goes before what is new.
        let held = [vec![old, new], vec![old]];
        assert_eq!(most_complete(&held), Some((old.set, vec![true, true])));
        // A node that does not say the epoch has the fragment all the same.
        let silent = StoredSet { epoch: 0, ..new };
        let held = [vec![silent], vec![old], vec![new]];
        assert_eq!(
            most_complete(&held),
            Some((new.set, vec![true, false, true]))
        );
    }
}
