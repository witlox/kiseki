//! Which fragments of a chunk belong together (I-L5).
//!
//! Content that is stored again after a rotation of the system key has the
//! same chunk id and another ciphertext. Then nodes can have fragments of
//! both, or some nodes of one and some of the other. A chunk is made of the
//! fragments of one [`FragmentSet`], so whoever counts, reads or copies
//! fragments does it for one set.

use kiseki_chunk::FragmentSet;

/// The set of which most nodes have their fragment, and which nodes do.
/// `held` has what each node has. Of two that are as complete, all who ask
/// the same nodes take the same one.
pub(crate) fn most_complete(held: &[Vec<FragmentSet>]) -> Option<(FragmentSet, Vec<bool>)> {
    let has = |set| held.iter().map(move |sets| sets.contains(set));
    let best = held.iter().flatten();
    let best = best.max_by_key(|set| (has(set).filter(|has| *has).count(), **set))?;
    Some((*best, has(best).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_is_judged_by_its_own_fragments() {
        let (a, b, c) = ([1; 16], [2; 16], [3; 16]);
        assert_eq!(most_complete(&[]), None);
        assert_eq!(most_complete(&[vec![], vec![]]), None);
        let held = [vec![a, b], vec![], vec![a], vec![a, c], vec![b]];
        let has_a = vec![true, false, true, true, false];
        assert_eq!(most_complete(&held), Some((a, has_a)));
        let as_complete = [vec![a], vec![b, a], vec![b]];
        let has_b = vec![false, true, true];
        assert_eq!(most_complete(&as_complete), Some((b, has_b)));
    }
}
