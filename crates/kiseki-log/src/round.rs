//! The round that moves a shard's settled floor (ADR-047 R3-2), as decisions
//! over what the voters answered. [`crate::raft_shard_store`] asks them and
//! proposes the result.

use std::collections::{BTreeMap, BTreeSet};

use kiseki_common::ids::NodeId;
use kiseki_common::time::HybridLogicalClock;

use crate::intent::{IntentError, PerspectiveSeq, WriteIntent};
use crate::settled::Settled;
use crate::voter::{Bar, VoterView, MAX_AHEAD_MS};

/// How far the floor stays behind the clocks. A put that takes longer is
/// refused.
pub(crate) const LAG_MS: u64 = 10_000;

/// What the voters answered, each once.
pub type Views = BTreeMap<NodeId, VoterView>;

/// The voters a leader counts, all of one membership.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Voters {
    /// Their nodes.
    pub ids: BTreeSet<u64>,
    /// Log index of the membership.
    pub index: u64,
    /// It is the step between two memberships.
    pub joint: bool,
}

impl Voters {
    /// Whether `min_acks` of them stay once the `draining` nodes are gone.
    pub(crate) fn can_give(&self, min_acks: usize, draining: &BTreeSet<u64>) -> bool {
        !self.joint && self.ids.difference(draining).count() >= min_acks
    }

    /// Whether so many of them are a majority.
    pub(crate) fn go_on_with(&self, here: usize) -> bool {
        !self.joint && here > self.ids.len() / 2
    }
}

/// How many complete voters every acknowledged intent has one among:
/// `N − min_acks + 1`, and at least a majority.
#[must_use]
pub fn overlap(voters: usize, min_acks: usize) -> usize {
    (voters + 1)
        .saturating_sub(min_acks)
        .max(voters / 2 + 1)
        .min(voters.max(1))
}

/// How many complete voters are among these views, each counted once.
pub(crate) fn complete<'a>(
    views: impl Iterator<Item = (&'a NodeId, &'a VoterView)>,
    voters: &BTreeSet<u64>,
) -> usize {
    let complete = views.filter(|(node, v)| voters.contains(&node.0) && v.loss.is_none());
    complete
        .map(|(node, _)| node)
        .collect::<BTreeSet<_>>()
        .len()
}

/// Refuse unless every intent that `min_acks` of the `voters` acknowledged
/// is in these views, or in the log: `overlap` of them are complete, or all
/// voters answered. (A power loss may have taken an intent from some, but
/// under F2 not from all that held it.)
///
/// # Errors
/// [`IntentError::InsufficientQuorum`].
pub fn require_overlap(
    views: &Views,
    voters: &BTreeSet<u64>,
    min_acks: usize,
) -> Result<(), IntentError> {
    let of_voters = || views.iter().filter(|(node, _)| voters.contains(&node.0));
    let need = overlap(voters.len(), min_acks);
    let have = complete(views.iter(), voters);
    let all = !voters.is_empty() && of_voters().count() == voters.len();
    if have >= need || all {
        Ok(())
    } else {
        Err(IntentError::InsufficientQuorum { have, need })
    }
}

/// Whether all voters but `gone` answered and none of them may have lost
/// anything (ADR-047 R3-9).
///
/// # Errors
/// [`IntentError::InsufficientQuorum`].
pub(crate) fn all_others_complete(
    voters: &Voters,
    gone: u64,
    views: &Views,
) -> Result<(), IntentError> {
    let complete = |n: &&u64| views.get(&NodeId(**n)).is_some_and(|v| v.loss.is_none());
    let others = || voters.ids.iter().filter(|n| **n != gone);
    let (have, need) = (others().filter(complete).count(), others().count());
    if !voters.joint && need > 0 && have == need {
        Ok(())
    } else {
        Err(IntentError::InsufficientQuorum { have, need })
    }
}

/// Whether the voters beside `gone` can do without it: each answered, may have lost nothing, and
/// acknowledges.
///
/// # Errors
/// [`IntentError::InsufficientQuorum`] if one of them does not.
pub(crate) fn others_ready(voters: &Voters, gone: u64, views: &Views) -> Result<(), IntentError> {
    all_others_complete(voters, gone, views)?;
    let sealed = views
        .iter()
        .filter(|(n, v)| n.0 != gone && v.sealed)
        .count();
    let need = voters.ids.iter().filter(|n| **n != gone).count();
    if sealed == 0 {
        Ok(())
    } else {
        Err(IntentError::InsufficientQuorum {
            have: need.saturating_sub(sealed),
            need,
        })
    }
}

/// The voters beside the one that goes that are missing when it is forced out
/// (ADR-047 R3-13).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Missing {
    /// They answer, and may have lost intents.
    pub unsure: BTreeSet<u64>,
    /// They do not answer.
    pub silent: BTreeSet<u64>,
}

impl Missing {
    pub(crate) fn of(voters: &Voters, gone: u64, views: &Views) -> Self {
        let mut missing = Self::default();
        for node in voters.ids.iter().filter(|n| **n != gone) {
            match views.get(&NodeId(*node)) {
                None => missing.silent.insert(*node),
                Some(view) if view.loss.is_some() => missing.unsure.insert(*node),
                Some(_) => continue,
            };
        }
        missing
    }

    /// Whether the admins who were `shown` that know of all that is missing now.
    /// One that was unsure must answer: it may have the only copy of a write, and
    /// they were not told that its answer would be missing.
    #[must_use]
    pub fn is_within(&self, shown: &Self) -> bool {
        let named = |n: &u64| shown.unsure.contains(n) || shown.silent.contains(n);
        self.silent.is_subset(&shown.silent) && self.unsure.iter().all(named)
    }
}

/// How far apart the clocks of the nodes may be (`A-NG18`).
const SKEW_MS: u64 = 5_000;

/// The clock whose reading a majority of the `voters` has reached.
pub(crate) fn majority_clock(
    clocks: &BTreeMap<NodeId, u64>,
    voters: &BTreeSet<u64>,
) -> Option<u64> {
    let of_voters = clocks.iter().filter(|(node, _)| voters.contains(&node.0));
    let mut times: Vec<u64> = of_voters.map(|(_, ms)| *ms).collect();
    times.sort_unstable_by(|a, b| b.cmp(a));
    times.get(voters.len() / 2).copied()
}

/// Above every sequence that a voter which does not answer can have accepted
/// until these `views` were given: its clock is not further ahead of theirs than
/// [`SKEW_MS`].
pub(crate) fn all_over_by(views: &Views) -> u64 {
    let clocks = views.values().map(|v| v.wall_ms.max(v.settled_ms));
    let latest = clocks.max().unwrap_or(u64::MAX);
    latest.saturating_add(MAX_AHEAD_MS + SKEW_MS)
}

/// A voter whose clock is so far from the middle one that nothing follows from
/// the clocks, and how far, in ms.
pub(crate) fn clock_off(views: &Views) -> Option<(u64, u64)> {
    let mut times: Vec<u64> = views.values().map(|v| v.wall_ms).collect();
    times.sort_unstable();
    let middle = *times.get(times.len() / 2)?;
    if times.last()? - times.first()? <= MAX_AHEAD_MS {
        return None;
    }
    let off = views.iter().map(|(n, v)| (v.wall_ms.abs_diff(middle), n.0));
    off.max().map(|(ms, node)| (node, ms))
}

/// The fences that may be lifted, as (who holds it, whom it is about): those
/// of voters that have promised the floor. It may have moved without them.
pub(crate) fn liftable(
    views: &Views,
    voters: &BTreeSet<u64>,
    floor: Option<PerspectiveSeq>,
) -> Vec<(NodeId, u64)> {
    let promised = |n: &u64| has_promised(views, *n, floor);
    let of = |(by, view): (&NodeId, &VoterView)| {
        let nodes = view.fenced.iter().copied();
        let nodes = nodes.filter(|n| voters.contains(n) && promised(n));
        nodes.map(|n| (*by, n)).collect::<Vec<_>>()
    };
    views.iter().flat_map(of).collect()
}

fn has_promised(views: &Views, node: u64, floor: Option<PerspectiveSeq>) -> bool {
    let view = views.get(&NodeId(node));
    view.is_some_and(|v| v.promise >= floor)
}

/// The voters that are sealed and may acknowledge again, if they stay. As for a
/// fence they must have promised the floor: it may have moved without them. And
/// they must have answered themselves: the view that a voter gave at its seal is
/// all there is of one that does not.
pub(crate) fn sealed_and_promised(
    answers: &Gathered,
    voters: &BTreeSet<u64>,
    floor: Option<PerspectiveSeq>,
) -> Vec<u64> {
    let views = &answers.views;
    let sealed = views.iter().filter(|(_, v)| v.sealed).map(|(n, _)| n.0);
    let answered = |n: &u64| !answers.parked.contains_key(&NodeId(*n));
    let may = |n: &u64| voters.contains(n) && answered(n) && has_promised(views, *n, floor);
    sealed.filter(may).collect()
}

/// The last sequence that a clock can stamp at `wall_ms`.
pub(crate) fn last_of(wall_ms: u64) -> PerspectiveSeq {
    PerspectiveSeq(HybridLogicalClock {
        physical_ms: wall_ms,
        logical: u32::MAX,
        node_id: NodeId(u64::MAX),
    })
}

/// The floor a round may ask for: what a majority of the clocks has passed by
/// [`LAG_MS`], or what is `barred`, if that is above `floor`.
pub(crate) fn next_floor(
    clocks: &BTreeMap<NodeId, u64>,
    voters: &BTreeSet<u64>,
    floor: Option<PerspectiveSeq>,
    barred: Option<PerspectiveSeq>,
) -> Option<PerspectiveSeq> {
    let reached = majority_clock(clocks, voters)?;
    let next = last_of(reached.checked_sub(LAG_MS)?);
    Some(next).max(barred).filter(|next| Some(*next) > floor)
}

/// The highest sequence that so many voters have promised to refuse that the
/// others are too few to acknowledge it.
///
/// Promises can be ahead of the clocks: these jumped, the leader was lost
/// before it proposed the floor, and they were set back. The shard then takes
/// no writes until its floor is there. The promise of a voter that the others
/// can do without is left alone: a floor ahead of the clocks takes every shard
/// of the cluster with it.
pub(crate) fn barred(
    promises: &BTreeMap<NodeId, PerspectiveSeq>,
    voters: &BTreeSet<u64>,
    min_acks: usize,
) -> Option<PerspectiveSeq> {
    let of_voters = promises.iter().filter(|(n, _)| voters.contains(&n.0));
    let mut seqs: Vec<PerspectiveSeq> = of_voters.map(|(_, seq)| *seq).collect();
    seqs.sort_unstable_by(|a, b| b.cmp(a));
    let quorum = min_acks.max(voters.len() / 2 + 1);
    seqs.get(voters.len().saturating_sub(quorum)).copied()
}

/// One gather, and what the leader knew when it began.
#[derive(Clone, Debug, Default)]
pub(crate) struct Gathered {
    /// The term that this node led in when it began.
    pub term: Option<u64>,
    pub voters: Voters,
    /// What the voters were asked to promise.
    pub asked: Option<PerspectiveSeq>,
    /// The losses that earlier gathers had shown.
    pub losses: BTreeMap<NodeId, u64>,
    pub views: Views,
    /// Whose view is the one it gave at its seal: it did not answer itself.
    pub parked: BTreeMap<NodeId, crate::fence::FenceStamp>,
}

/// What a gather allows once the log has the intents it returned.
#[derive(Debug, Default)]
pub(crate) struct Settling {
    floor: Option<(PerspectiveSeq, u64)>,
    below: BTreeSet<PerspectiveSeq>,
    losses: Vec<(NodeId, u64)>,
    all: BTreeSet<PerspectiveSeq>,
}

impl Settling {
    pub(crate) fn of(gathered: &Gathered, min_acks: usize) -> Self {
        let Gathered {
            voters,
            asked,
            losses,
            views,
            ..
        } = gathered;
        let seqs = views.values().flat_map(|v| &v.pending);
        let all: BTreeSet<_> = seqs.map(|i| i.perspective_seq).collect();
        let mut settling = Self::default();
        if voters.joint {
            return settling;
        }
        if let Some(floor) = *asked {
            // Only an answer that promises it counts. Not a seal in place of
            // the promise: the leader lifts it if the voter stays.
            let mut promised = views.clone();
            promised.retain(|_, v| v.promise >= Some(floor));
            if require_overlap(&promised, &voters.ids, min_acks).is_ok() {
                settling.floor = Some((floor, voters.index));
                settling.below = all.range(..=floor).copied().collect();
            }
        }
        // A loss is made good by the answers of all voters. It must have been
        // known before they were asked: a voter that answered before another
        // one's loss may have acknowledged an intent with it in between.
        if voters.ids.iter().all(|n| views.contains_key(&NodeId(*n))) {
            let lost = views.iter().filter_map(|(n, v)| Some((*n, v.loss?)));
            settling.losses = lost.filter(|(n, l)| losses.get(n) == Some(l)).collect();
            settling.all = all;
        }
        settling
    }

    /// The floor to propose, and the membership it was counted with, once the
    /// log has everything at or below it. Answers it once.
    pub(crate) fn floor_due(&mut self, settled: &Settled) -> Option<(PerspectiveSeq, u64)> {
        self.below.retain(|s| !settled.covers(*s));
        self.floor.take_if(|_| self.below.is_empty())
    }

    /// The losses that are made good, once the log has everything that was
    /// returned. Answers them once.
    pub(crate) fn losses_due(&mut self, settled: &Settled) -> Vec<(NodeId, u64)> {
        if self.losses.is_empty() {
            return Vec::new();
        }
        self.all.retain(|s| !settled.covers(*s));
        if self.all.is_empty() {
            std::mem::take(&mut self.losses)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.floor.is_none() && self.losses.is_empty()
    }
}

/// What the log still needs before a split can be cut (ADR-033 §3a).
#[derive(Debug)]
pub(crate) struct Cutting {
    number: u64,
    membership: u64,
    held: BTreeSet<PerspectiveSeq>,
}

impl Cutting {
    /// `Some` once so many voters have stopped acknowledging intents for the
    /// upper half that the others are too few, and the leader knows what they
    /// acknowledged before.
    pub(crate) fn of(gathered: &Gathered, bar: &Bar, min_acks: usize) -> Option<Self> {
        let voters = &gathered.voters;
        let mut stopped = gathered.views.clone();
        // Not a seal in place of the note: a drain that ends may lift a seal.
        stopped.retain(|_, v| v.barred.contains(&bar.number));
        if voters.joint || require_overlap(&stopped, &voters.ids, min_acks).is_err() {
            return None;
        }
        let moves = |i: &&WriteIntent| i.append.delta.hashed_key >= bar.from;
        let held = stopped.values().flat_map(|v| &v.pending).filter(moves);
        Some(Self {
            number: bar.number,
            membership: voters.index,
            held: held.map(|i| i.perspective_seq).collect(),
        })
    }

    /// The split, and the membership it was counted with, once the log has all
    /// of it.
    pub(crate) fn due(&mut self, settled: &Settled) -> Option<(u64, u64)> {
        self.held.retain(|s| !settled.covers(*s));
        self.held
            .is_empty()
            .then_some((self.number, self.membership))
    }

    /// Whether it was counted for split `number` under this membership.
    pub(crate) fn is_for(&self, number: u64, membership: u64) -> bool {
        (self.number, self.membership) == (number, membership)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::intent::test_intent;

    fn at(ms: u64) -> PerspectiveSeq {
        test_intent(ms).perspective_seq
    }

    fn view(pending: &[u64]) -> VoterView {
        VoterView {
            pending: pending.iter().map(|ms| test_intent(*ms)).collect(),
            ..VoterView::default()
        }
    }

    fn lost(pending: &[u64]) -> VoterView {
        VoterView {
            loss: Some(1),
            ..view(pending)
        }
    }

    fn views<const N: usize>(of: [(u64, VoterView); N]) -> Views {
        of.into_iter().map(|(n, v)| (NodeId(n), v)).collect()
    }

    fn voters(n: u64) -> BTreeSet<u64> {
        (1..=n).collect()
    }

    /// I-L17: the split is cut only once so many voters have stopped that the
    /// others cannot acknowledge a write to the upper half, and the log has
    /// what those had acknowledged, also what only one of them holds.
    #[test]
    fn a_cut_waits_for_the_voters_and_for_the_log() {
        let bar = Bar {
            number: 5,
            from: [0x80; 32],
            index: 7,
        };
        let holding = |held: &[(u64, u8)], barred: &[u64]| {
            let pending = held.iter().map(|(ms, key)| {
                let mut intent = test_intent(*ms);
                intent.append.delta.hashed_key = [*key; 32];
                intent
            });
            VoterView {
                pending: pending.collect(),
                barred: barred.to_vec(),
                ..VoterView::default()
            }
        };
        let of = |views: Views| {
            let voters = Voters {
                ids: voters(3),
                index: 9,
                joint: false,
            };
            let gathered = Gathered {
                voters,
                views,
                ..Gathered::default()
            };
            Cutting::of(&gathered, &bar, 2)
        };
        let noted = || holding(&[(1, 0x10), (2, 0x90)], &[5]);
        assert!(of(views([(1, noted())])).is_none(), "too few");
        let other = holding(&[(3, 0x90)], &[4]);
        assert!(of(views([(1, noted()), (2, other)])).is_none(), "no note");
        let sealed = VoterView {
            sealed: true,
            ..holding(&[], &[])
        };
        assert!(of(views([(1, noted()), (2, sealed)])).is_none(), "a seal");
        let lost = VoterView {
            loss: Some(1),
            ..noted()
        };
        assert!(of(views([(1, noted()), (2, lost)])).is_none(), "a loss");

        let only_here = holding(&[(3, 0x80)], &[5]);
        let mut cutting = of(views([(1, noted()), (2, only_here)])).unwrap();
        let mut log = Settled::default();
        assert_eq!(cutting.due(&log), None);
        assert!(log.enter(at(2)));
        assert_eq!(cutting.due(&log), None);
        assert!(log.enter(at(3)));
        assert_eq!(cutting.due(&log), Some((5, 9)), "the lower half goes on");
    }

    #[test]
    fn overlap_meets_every_acknowledgement() {
        for n in 1..=7 {
            for acks in 1..=n {
                assert!(overlap(n, acks) + acks > n, "{n} voters, {acks} acks");
                assert!(overlap(n, acks) <= n);
                assert!(2 * overlap(n, acks) > n);
            }
        }
        assert_eq!(overlap(3, 2), 2);
        assert_eq!(overlap(6, 2), 5);
        assert_eq!(overlap(1, 2), 1);
    }

    /// I-L16, I-V3: a voter that may have lost its last writes does not
    /// vouch for them, unless every voter answered.
    #[test]
    fn a_voter_with_a_loss_counts_only_among_all() {
        let ask = |v: Views| require_overlap(&v, &voters(3), 2).is_ok();
        assert!(ask(views([(1, view(&[])), (2, view(&[]))])));
        assert!(!ask(views([(1, view(&[])), (2, lost(&[]))])));
        assert!(ask(views([(1, view(&[])), (2, lost(&[])), (3, lost(&[]))])));
        // A node that is no voter counts for nothing.
        assert!(!ask(views([(1, view(&[])), (9, view(&[]))])));
        assert!(require_overlap(&Views::new(), &voters(0), 2).is_err());
    }

    #[test]
    fn the_floor_follows_the_clocks_of_a_majority() {
        let next = |clocks: &[(u64, u64)], floor| {
            let clocks = clocks.iter().map(|(n, ms)| (NodeId(*n), *ms)).collect();
            next_floor(&clocks, &voters(3), floor, None).map(|f| f.0.physical_ms)
        };
        // One fast clock does not move it, one slow clock does not hold it.
        assert_eq!(
            next(&[(1, 90_000), (2, 30_000), (3, 0)], None),
            Some(20_000)
        );
        assert_eq!(next(&[(1, 90_000)], None), None, "no majority");
        assert_eq!(next(&[(1, 90_000), (9, 90_000)], None), None);
        assert_eq!(next(&[(1, 9_000), (2, 9_000)], None), None);
        assert_eq!(next(&[(1, 30_000), (2, 30_000)], Some(at(20_001))), None);
    }

    /// The floor can stop at the very time of the last write. That one is settled then, and with
    /// nothing above the floor an idle shard asks for no higher one.
    #[test]
    fn a_floor_at_the_time_of_a_write_settles_it() {
        let write = at(20_000);
        let mut settled = Settled::default();
        assert!(settled.enter(write));
        let clocks = (1..=3).map(|n| (NodeId(n), 30_000)).collect();
        let floor = next_floor(&clocks, &voters(3), None, None).unwrap();
        assert_eq!(floor.0.physical_ms, write.0.physical_ms);
        assert!(settled.settle(floor).contains(&write));
        assert_eq!(settled.len_above(), 0);
    }

    #[test]
    fn a_fence_is_lifted_from_a_voter_that_has_promised_the_floor() {
        let floor = crate::intent::test_intent(7).perspective_seq;
        let holder = VoterView {
            fenced: vec![2, 3, 9],
            ..VoterView::default()
        };
        let promised = VoterView {
            promise: Some(floor),
            ..VoterView::default()
        };
        let views = |two| Views::from([(NodeId(1), holder.clone()), (NodeId(2), two)]);
        let lifted = |two, floor| liftable(&views(two), &voters(3), floor);
        assert_eq!(lifted(promised, Some(floor)), [(NodeId(1), 2)]);
        assert_eq!(lifted(VoterView::default(), Some(floor)), []);
        assert_eq!(lifted(VoterView::default(), None), [(NodeId(1), 2)]);
    }

    #[test]
    fn a_voter_is_fenced_only_with_all_others_there_and_complete() {
        let fenced = |views: Views, joint| {
            let voters = Voters {
                ids: voters(4),
                index: 1,
                joint,
            };
            all_others_complete(&voters, 4, &views).is_ok()
        };
        let held = |n| (n, view(&[]));
        assert!(fenced(views([held(1), held(2), held(3)]), false));
        assert!(!fenced(views([held(1), held(2), held(3)]), true));
        assert!(!fenced(views([held(1), held(2)]), false));
        assert!(!fenced(views([held(1), held(2), held(4)]), false));
        assert!(!fenced(views([held(1), held(2), (3, lost(&[]))]), false));
    }

    #[test]
    fn a_voter_that_leaves_gives_no_acks() {
        let four = |joint| Voters {
            ids: voters(4),
            index: 1,
            joint,
        };
        assert!(four(false).can_give(4, &[9].into()));
        assert!(!four(false).can_give(4, &[2].into()));
        assert!(!four(true).can_give(2, &[].into()));
    }

    /// Only a promise that leaves too few voters for a write is followed.
    #[test]
    fn a_promise_counts_once_the_others_are_too_few() {
        let of = |promises: &[(u64, u64)], n, min_acks| {
            let promises = promises.iter().map(|(n, ms)| (NodeId(*n), at(*ms)));
            barred(&promises.collect(), &voters(n), min_acks)
        };
        assert_eq!(of(&[(1, 90)], 3, 2), None);
        assert_eq!(of(&[(1, 90), (2, 5), (3, 5)], 3, 2), Some(at(5)));
        assert_eq!(of(&[(1, 90), (2, 80), (3, 5)], 3, 2), Some(at(80)));
        assert_eq!(of(&[(1, 90), (9, 90)], 3, 2), None, "9 is no voter");
        assert_eq!(of(&[(1, 90), (2, 90)], 5, 2), None);
        assert_eq!(of(&[(1, 90), (2, 90), (3, 90)], 5, 2), Some(at(90)));
        // Every voter is needed.
        assert_eq!(of(&[(1, 90)], 3, 3), Some(at(90)));
    }

    #[test]
    fn the_floor_catches_up_with_what_is_barred() {
        let clocks = [(NodeId(1), 30_000), (NodeId(2), 30_000)].into();
        let next = |floor, barred| next_floor(&clocks, &voters(3), floor, barred);
        assert_eq!(next(None, Some(at(90_000))), Some(at(90_000)));
        assert_eq!(next(Some(at(90_000)), Some(at(90_000))), None);
        assert!(next(None, Some(at(1))) > Some(at(1)));
    }

    fn gathered(asked: u64, views: Views) -> Gathered {
        Gathered {
            voters: Voters {
                ids: voters(3),
                index: 7,
                joint: false,
            },
            asked: Some(at(asked)),
            views,
            ..Gathered::default()
        }
    }

    fn log_of(seqs: &[u64]) -> Settled {
        let mut log = Settled::default();
        assert!(seqs.iter().all(|ms| log.enter(at(*ms))));
        log
    }

    fn promised(ms: u64, view: VoterView) -> VoterView {
        VoterView {
            promise: Some(at(ms)),
            ..view
        }
    }

    /// I-L16: the floor moves only once the log has every intent the answers
    /// held at or below it.
    #[test]
    fn a_floor_waits_for_what_the_answers_held() {
        let two = views([
            (1, promised(5, view(&[3]))),
            (2, promised(5, view(&[4, 9]))),
        ]);
        let mut settling = Settling::of(&gathered(5, two), 2);
        assert_eq!(settling.floor_due(&log_of(&[3])), None);
        let log = log_of(&[3, 4]);
        assert_eq!(settling.floor_due(&log), Some((at(5), 7)));
        assert_eq!(settling.floor_due(&log), None, "once");
        assert!(settling.is_done());
    }

    /// ADR-030: a voter gives up its vote only if each of the others answers, may have lost
    /// nothing, and acknowledges.
    #[test]
    fn who_stays_must_be_ready() {
        let sealed = || VoterView {
            sealed: true,
            ..view(&[])
        };
        let all = |ids| Voters {
            ids,
            index: 7,
            joint: false,
        };
        let ready = |two: VoterView, four: VoterView| {
            let views = views([(1, view(&[])), (2, two), (4, four)]);
            others_ready(&all(voters(4)), 3, &views).is_ok()
        };
        assert!(ready(view(&[3]), view(&[])));
        assert!(!ready(sealed(), view(&[])));
        assert!(!ready(view(&[]), lost(&[])));
        let away = views([(1, view(&[])), (2, view(&[]))]);
        assert!(others_ready(&all(voters(4)), 3, &away).is_err());
        assert!(others_ready(&all(voters(3)), 3, &away).is_ok());
        let goes = views([(1, view(&[])), (2, view(&[])), (3, sealed())]);
        assert!(others_ready(&all(voters(3)), 3, &goes).is_ok());
    }

    #[test]
    fn a_floor_needs_the_promise_of_enough_voters() {
        let log = Settled::default();
        let due = |g: &Gathered| Settling::of(g, 2).floor_due(&log).is_some();
        let kept = promised(5, view(&[]));
        assert!(due(&gathered(
            5,
            views([(1, kept.clone()), (2, kept.clone())])
        )));
        let older = promised(4, view(&[]));
        assert!(!due(&gathered(5, views([(1, kept.clone()), (2, older)]))));
        // The seal of a voter that stays is lifted, and then only its promise binds it.
        let sealed = VoterView {
            sealed: true,
            ..view(&[])
        };
        assert!(!due(&gathered(5, views([(1, kept.clone()), (2, sealed)]))));
        let mut joint = gathered(5, views([(1, kept.clone()), (2, kept)]));
        joint.voters.joint = true;
        assert!(!due(&joint));
    }

    /// ADR-047 R3-9: a seal is lifted once the voter itself has said that it is
    /// sealed and has promised the floor.
    #[test]
    fn a_seal_is_lifted_after_the_promise_of_a_voter_that_answers() {
        let sealed = |promise| VoterView {
            sealed: true,
            ..promised(promise, view(&[]))
        };
        let open = promised(5, view(&[]));
        let mut round = gathered(5, views([(1, open), (2, sealed(5)), (3, sealed(4))]));
        let may = |round: &Gathered, nodes: u64, floor| {
            sealed_and_promised(round, &voters(nodes), Some(at(floor)))
        };
        assert_eq!(may(&round, 3, 5), [2]);
        assert_eq!(may(&round, 3, 4), [2, 3]);
        assert_eq!(may(&round, 2, 4), [2], "node 3 is no voter");
        let stamp = crate::fence::FenceStamp::default();
        round.parked.insert(NodeId(2), stamp);
        assert_eq!(may(&round, 3, 5), [0; 0], "the view of its seal");
    }

    /// A loss is made good by the answers of all, once the log has all of
    /// them, and only if it was known before they were asked.
    #[test]
    fn a_loss_is_made_good_by_the_answers_of_all() {
        let all = || views([(1, view(&[3])), (2, lost(&[])), (3, view(&[9]))]);
        let mut round = gathered(5, all());
        let log = log_of(&[3, 9]);
        let due = |g: &Gathered, log: &Settled| Settling::of(g, 2).losses_due(log);
        assert_eq!(due(&round, &log), [], "it may have happened meanwhile");
        round.losses.insert(NodeId(2), 1);
        assert_eq!(due(&round, &log), [(NodeId(2), 1)]);
        assert_eq!(due(&round, &log_of(&[3])), []);
        round.views.remove(&NodeId(3));
        assert_eq!(due(&round, &log), []);
    }

    /// ADR-047 R3-13: a forced removal goes on only if nothing more is missing than
    /// the admins were shown, and those they were told would answer do.
    #[test]
    fn a_removal_loses_no_more_than_was_shown() {
        let of = |ids: u64| Voters {
            ids: voters(ids),
            index: 7,
            joint: false,
        };
        let now = Missing::of(&of(5), 1, &views([(2, view(&[])), (3, lost(&[]))]));
        let missing = |unsure: &[u64], silent: &[u64]| Missing {
            unsure: unsure.iter().copied().collect(),
            silent: silent.iter().copied().collect(),
        };
        assert_eq!(now, missing(&[3], &[4, 5]));
        assert!(now.is_within(&now));
        assert!(now.is_within(&missing(&[], &[3, 4, 5])), "3 has come back");
        assert!(now.is_within(&missing(&[2, 3], &[4, 5])), "2 is complete");
        assert!(!now.is_within(&missing(&[], &[4, 5])), "3 was not named");
        assert!(!now.is_within(&missing(&[3], &[4])), "5 was not named");
        assert!(!now.is_within(&missing(&[3, 5], &[4])), "5 was to answer");

        assert!(of(5).go_on_with(3) && !of(5).go_on_with(2));
        assert!(!of(4).go_on_with(2), "half of them");
    }

    /// ADR-047 R3-13: above what a voter that does not answer may have accepted,
    /// by the latest clock or floor that the others know.
    #[test]
    fn the_floor_of_a_removal_is_above_what_the_others_can_have() {
        let at = |wall_ms, settled_ms| VoterView {
            wall_ms,
            settled_ms,
            ..VoterView::default()
        };
        let clocks = views([(1, at(100_000, 0)), (2, at(103_000, 0))]);
        assert_eq!(all_over_by(&clocks), 128_000);
        let settled = views([(1, at(100_000, 110_000)), (2, at(103_000, 0))]);
        assert_eq!(all_over_by(&settled), 135_000);

        assert_eq!(clock_off(&clocks), None);
        let ahead = [
            (1, at(100_000, 0)),
            (2, at(130_000, 0)),
            (3, at(101_000, 0)),
        ];
        assert_eq!(clock_off(&views(ahead)), Some((2, 29_000)));
        let behind = [(1, at(79_999, 0)), (2, at(100_000, 0)), (3, at(100_000, 0))];
        assert_eq!(clock_off(&views(behind)), Some((1, 20_001)));
    }
}
