//! Votes leave slow disks (`I-SF3`, `I-SF4`; ADR-030, amendment of 2027-01-01). What is to be done
//! with one shard; [`super::mover`] does it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use kiseki_log::raft::MembershipView;
use kiseki_proto::v1::room_for_a_shard_response::Disk;

use super::waits::Rests;

/// What a node says of itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OfVotes {
    /// Whether its logs are on a fast disk. `None`: it does not know.
    pub(crate) fast: Option<bool>,
    /// It knows its disk, the moves are not switched off there, and it has run for a while.
    pub(crate) takes_part: bool,
}

impl OfVotes {
    pub(crate) fn disk(self) -> Disk {
        match self.fast {
            None => Disk::NotKnown,
            Some(true) => Disk::Fast,
            Some(false) => Disk::Slow,
        }
    }

    /// `None`: the node is of an older version.
    pub(super) fn from_proto(disk: Disk, takes_part: bool) -> Option<Self> {
        let fast = match disk {
            Disk::Unspecified => return None,
            Disk::NotKnown => None,
            Disk::Fast => Some(true),
            Disk::Slow => Some(false),
        };
        Some(Self { fast, takes_part })
    }
}

/// What this node says of itself.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Here {
    fast: Option<bool>,
    off: bool,
    /// From when on it takes part.
    from: Instant,
}

impl Here {
    /// For a node that starts now.
    pub(crate) fn new(fast: Option<bool>, off: bool, faster: u32) -> Self {
        let from = Instant::now() + Rests::first(faster);
        Self { fast, off, from }
    }

    pub(crate) fn says(&self) -> OfVotes {
        OfVotes {
            fast: self.fast,
            takes_part: self.fast.is_some() && !self.off && Instant::now() >= self.from,
        }
    }
}

/// `KISEKI_SYSTEM_DISK_KIND`, or what the kernel says of the disks behind `data_dir`.
///
/// # Errors
/// The setting is neither `fast` nor `slow`.
pub(crate) fn is_fast(
    set: Option<&str>,
    data_dir: Option<&std::path::Path>,
) -> Result<Option<bool>, String> {
    match set.map(str::trim) {
        None | Some("") => {
            let rotates = data_dir.and_then(crate::shared_disk::rotates);
            Ok(rotates.map(|rotates| !rotates))
        }
        Some(set) if set.eq_ignore_ascii_case("fast") => Ok(Some(true)),
        Some(set) if set.eq_ignore_ascii_case("slow") => Ok(Some(false)),
        Some(set) => Err(format!(
            "KISEKI_SYSTEM_DISK_KIND is `fast` or `slow`, and not `{set}`"
        )),
    }
}

/// What is to be done next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Step {
    /// The shard has a voter too many: a slow one gives up its vote.
    Take,
    /// It has too few fast voters: a fast learner gets a vote.
    Give,
    /// Its leader is slow: a fast voter is to lead.
    Lead,
}

/// Why a shard that does not meet the goal is left as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Against {
    /// Its voters changed a short time ago, or this node has just begun to lead it.
    Waits,
    /// Others come first.
    Turn,
    Maintenance,
    /// A split, a merge, or another change of the members.
    Another,
    /// A node drains.
    Drains,
    /// A member has lost its disk.
    Lost,
    /// A voter is silent, of an older version, has just started, or takes no part.
    Node,
    /// Too few of the members are fast.
    NoFast,
    /// Each fast node that could help has as much as it should.
    NoRoom,
    /// The one that could help is behind, or too few would hold the base.
    Behind,
    /// The step was begun, and did not succeed.
    Failed,
}

impl Against {
    pub(super) const ALL: [Self; 11] = [
        Self::Waits,
        Self::Turn,
        Self::Maintenance,
        Self::Another,
        Self::Drains,
        Self::Lost,
        Self::Node,
        Self::NoFast,
        Self::NoRoom,
        Self::Behind,
        Self::Failed,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Waits => "waits",
            Self::Turn => "turn",
            Self::Maintenance => "maintenance",
            Self::Another => "another_change",
            Self::Drains => "node_drains",
            Self::Lost => "lost_disk",
            Self::Node => "node",
            Self::NoFast => "no_fast_nodes",
            Self::NoRoom => "fast_nodes_full",
            Self::Behind => "behind",
            Self::Failed => "failed",
        }
    }
}

/// What the nodes are, and what they have, as one of them knows it.
#[derive(Clone, Debug, Default)]
pub(super) struct Nodes {
    /// What those said that answered the last time.
    pub(super) says: BTreeMap<u64, OfVotes>,
    /// Those that drain, and those that are evicted.
    pub(super) leaves: BTreeSet<u64>,
    /// One of them is not evicted yet.
    pub(super) is_draining: bool,
    /// How many there are beside [`Self::leaves`].
    pub(super) count: usize,
    /// How many shards each votes in, and leads.
    pub(super) votes: BTreeMap<u64, usize>,
    pub(super) leads: BTreeMap<u64, usize>,
}

impl Nodes {
    fn takes_part(&self, node: u64) -> bool {
        self.says.get(&node).is_some_and(|says| says.takes_part)
    }

    /// One that takes part, and is fast.
    pub(super) fn is_fast(&self, node: u64) -> bool {
        self.takes_part(node) && self.says.get(&node).is_some_and(|s| s.fast == Some(true))
    }

    fn is_slow(&self, node: u64) -> bool {
        self.takes_part(node) && self.says.get(&node).is_some_and(|s| s.fast == Some(false))
    }

    /// With one more vote it has at most twice the average.
    pub(super) fn may_vote_more(&self, node: u64) -> bool {
        self.has_room(&self.votes, node, 2)
    }

    /// With one more shard it leads at most three times the average.
    pub(super) fn may_lead_more(&self, node: u64) -> bool {
        self.has_room(&self.leads, node, 3)
    }

    fn has_room(&self, of: &BTreeMap<u64, usize>, node: u64, times: usize) -> bool {
        let has = of.get(&node).copied().unwrap_or(0);
        let all: usize = of.values().sum();
        has == 0 || (has + 1) * self.count <= times * all
    }
}

/// One shard, as every node sees it.
#[derive(Clone, Debug)]
pub(super) struct Of<'a> {
    pub(super) view: &'a MembershipView,
    /// How many voters it is to have, if that is known.
    pub(super) want: Option<usize>,
    /// What holds up every step there.
    pub(super) against: Option<Against>,
    /// Its voters changed a short time ago.
    pub(super) waits: bool,
}

/// What is to be done with the shard next, as far as every node can tell, or what is against it.
/// `Ok(None)`: it meets the goal, a majority of its voters is fast and so is its leader.
pub(super) fn next(of: &Of<'_>, nodes: &Nodes) -> Result<Option<Step>, Against> {
    let view = of.view;
    let Some(want) = of.want else {
        return Err(Against::Waits);
    };
    let majority = want / 2 + 1;
    let fast = |ids: &BTreeSet<u64>| ids.iter().filter(|n| nodes.is_fast(**n)).count();
    let (voting, learning) = (fast(&view.voters), fast(&view.learners));
    let leader = view.leader.filter(|leader| view.voters.contains(leader));
    let may_go = |n: &&u64| nodes.is_slow(**n) && Some(**n) != leader;
    let step = if view.voters.len() > want && view.voters.iter().any(|n| may_go(&n)) {
        Some(Step::Take)
    } else if voting < majority {
        Some(Step::Give)
    } else if leader.is_some_and(|leader| nodes.is_slow(leader)) {
        Some(Step::Lead)
    } else {
        None
    };
    if !view.voters.iter().all(|n| nodes.takes_part(*n)) {
        return Err(Against::Node);
    }
    let Some(step) = step else {
        return Ok(None);
    };
    if let Some(against) = of.against {
        return Err(against);
    }
    if view.voters.len() < want || leader.is_none() || view.joint {
        return Err(Against::Another);
    }
    let mut members = view.voters.union(&view.learners);
    if members.any(|n| nodes.leaves.contains(n)) {
        return Err(Against::Drains);
    }
    if voting + learning == 0 {
        return Err(Against::NoFast);
    }
    if step == Step::Take {
        return Ok(Some(step));
    }
    if nodes.is_draining {
        return Err(Against::Drains);
    }
    if voting + learning < majority {
        return Err(Against::NoFast);
    }
    if step == Step::Lead {
        return Ok(Some(step));
    }
    if of.waits {
        return Err(Against::Waits);
    }
    let mut may = view.learners.iter().filter(|n| nodes.is_fast(**n));
    if !may.any(|n| nodes.may_vote_more(*n)) {
        return Err(Against::NoRoom);
    }
    Ok(Some(step))
}

/// Whether `node` may give up its vote: it is slow and does not lead, and a majority of those that
/// stay hold the base.
pub(super) fn may_give_up(
    view: &MembershipView,
    nodes: &Nodes,
    holders: &BTreeSet<u64>,
    node: u64,
) -> bool {
    let staying = view.voters.iter().filter(|n| **n != node);
    let holding = staying.filter(|n| holders.contains(n)).count();
    view.voters.contains(&node)
        && nodes.is_slow(node)
        && Some(node) != view.leader
        && holding * 2 > view.voters.len() - 1
}

/// Who gives up its vote, the best one first: of those that may one that does not hold the base,
/// then the one that is furthest behind, then the one with the highest id.
pub(super) fn who_gives_up(
    view: &MembershipView,
    nodes: &Nodes,
    holders: &BTreeSet<u64>,
) -> Vec<u64> {
    let may = view.voters.iter().copied();
    let may = may.filter(|n| may_give_up(view, nodes, holders, *n));
    let mut may: Vec<u64> = may.collect();
    may.sort_by_key(|n| {
        let has = view.matched.get(n).copied().unwrap_or(0);
        (holders.contains(n), has, std::cmp::Reverse(*n))
    });
    may
}

/// Whether `node` may get a vote once it [`has_all`]: a fast learner that holds the base.
pub(super) fn may_get_it(
    view: &MembershipView,
    nodes: &Nodes,
    holders: &BTreeSet<u64>,
    node: u64,
) -> bool {
    view.learners.contains(&node)
        && nodes.is_fast(node)
        && nodes.may_vote_more(node)
        && holders.contains(&node)
}

/// Whether `node` has all that is committed (`I-SF3`). While clients write that changes from one
/// moment to the next.
pub(super) fn has_all(view: &MembershipView, node: u64) -> bool {
    let has = view.matched.get(&node).copied().unwrap_or(0);
    kiseki_control::node_drain_kernel::can_promote_caught_up_learner(has, view.committed)
}

/// Who gets a vote: of those that may one that has all now, then the one with the fewest votes,
/// then the one with the lowest id.
pub(super) fn who_gets_it(
    view: &MembershipView,
    nodes: &Nodes,
    holders: &BTreeSet<u64>,
) -> Option<u64> {
    let may = view.learners.iter().copied();
    let may = may.filter(|n| may_get_it(view, nodes, holders, *n));
    may.min_by_key(|n| {
        let votes = nodes.votes.get(n).copied().unwrap_or(0);
        (!has_all(view, *n), votes, *n)
    })
}

/// How long a slow node leads a shard before it hands it over: a leader that has just been
/// elected may be the only one that can lead now.
pub(super) const LEADS_FOR: Duration = Duration::from_secs(600);

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[u64]) -> BTreeSet<u64> {
        ids.iter().copied().collect()
    }

    /// Led by the first voter. All have all.
    fn view(voters: &[u64], learners: &[u64]) -> MembershipView {
        MembershipView {
            local: voters[0],
            leader: Some(voters[0]),
            voters: set(voters),
            learners: set(learners),
            committed: 10,
            matched: voters.iter().chain(learners).map(|n| (*n, 10)).collect(),
            joint: false,
        }
    }

    /// Nodes 1 to 6, of which these are fast.
    fn nodes(fast: &[u64]) -> Nodes {
        let says = |n| OfVotes {
            fast: Some(fast.contains(&n)),
            takes_part: true,
        };
        Nodes {
            says: (1..=6).map(|n| (n, says(n))).collect(),
            count: 6,
            ..Nodes::default()
        }
    }

    fn of(view: &MembershipView) -> Of<'_> {
        Of {
            view,
            want: Some(3),
            against: None,
            waits: false,
        }
    }

    #[test]
    fn a_majority_and_the_leader_are_to_be_fast() {
        let asked = |voters: &[u64], learners: &[u64], fast: &[u64]| {
            next(&of(&view(voters, learners)), &nodes(fast))
        };
        assert_eq!(asked(&[1, 2, 3], &[4, 5, 6], &[1, 2, 4]), Ok(None));
        assert_eq!(asked(&[1, 2, 3], &[4, 5, 6], &[1, 4]), Ok(Some(Step::Give)));
        // With the vote of 4 there is one too many, and then nothing is left to do.
        assert_eq!(asked(&[1, 2, 3, 4], &[5, 6], &[1, 4]), Ok(Some(Step::Take)));
        assert_eq!(asked(&[1, 2, 4], &[3, 5, 6], &[1, 4]), Ok(None));
        assert_eq!(asked(&[3, 1, 4], &[2, 5, 6], &[1, 4]), Ok(Some(Step::Lead)));
        // The slow one leads: first it hands over.
        assert_eq!(asked(&[3, 1, 2, 4], &[5], &[1, 2, 4]), Ok(Some(Step::Lead)));
        // A drain that was given up left four fast ones. That does no harm.
        assert_eq!(asked(&[1, 2, 3, 4], &[], &[1, 2, 3, 4]), Ok(None));
    }

    #[test]
    fn disks_that_do_not_differ_change_nothing() {
        let asked = |voters: &[u64], learners: &[u64], fast: &[u64]| {
            next(&of(&view(voters, learners)), &nodes(fast))
        };
        assert_eq!(asked(&[1, 2, 3], &[4, 5], &[]), Err(Against::NoFast));
        assert_eq!(asked(&[1, 2, 3, 4], &[5], &[]), Err(Against::NoFast));
        assert_eq!(asked(&[1, 2, 3], &[4, 5], &[4]), Err(Against::NoFast));
        assert_eq!(asked(&[1, 2, 3], &[4, 5], &[1, 2, 3, 4, 5]), Ok(None));
    }

    /// A shard is left alone as long as one of its voters is not known.
    #[test]
    fn a_voter_that_takes_no_part_holds_up_every_step() {
        let silent = |nodes: &mut Nodes| nodes.says.remove(&3).map(|_| ());
        let just_started = |nodes: &mut Nodes| {
            let says = nodes.says.get_mut(&3)?;
            says.takes_part = false;
            Some(())
        };
        for voters in [&[1, 2, 3][..], &[1, 2, 3, 4], &[2, 1, 3]] {
            for away in [silent, just_started] as [fn(&mut Nodes) -> Option<()>; 2] {
                let mut nodes = nodes(&[1, 4, 3]);
                let view = view(voters, &[5]);
                away(&mut nodes).unwrap();
                assert_eq!(next(&of(&view), &nodes), Err(Against::Node), "{voters:?}");
            }
        }
        // Nor does a learner that takes no part get a vote.
        let mut nodes = nodes(&[1, 4]);
        nodes.says.remove(&4);
        let view = view(&[1, 2, 3], &[4]);
        assert_eq!(next(&of(&view), &nodes), Err(Against::NoFast));
    }

    /// What is begun is ended also while another node drains and while the shard waits, but the
    /// switch and maintenance stop that, too.
    #[test]
    fn what_holds_up_which_step() {
        let give = view(&[1, 2, 3], &[4, 5]);
        let take = view(&[1, 2, 3, 4], &[5]);
        let lead = view(&[3, 1, 4], &[2, 5]);
        let nodes = nodes(&[1, 4]);
        for view in [&give, &take, &lead] {
            for against in [Against::Maintenance, Against::Another, Against::Lost] {
                let against = Some(against);
                let of = Of {
                    against,
                    ..of(view)
                };
                assert_eq!(next(&of, &nodes).err(), against);
            }
            let want = None;
            assert!(next(&Of { want, ..of(view) }, &nodes).is_err(), "not known");
            let mut leaderless = view.clone();
            leaderless.leader = None;
            let step = next(&of(&leaderless), &nodes);
            assert!(!matches!(step, Ok(Some(_))), "{step:?}");
            let mut half_made = view.clone();
            half_made.joint = true;
            assert_eq!(next(&of(&half_made), &nodes), Err(Against::Another));
            let mut nodes = nodes.clone();
            nodes.leaves = set(&[5]);
            assert_eq!(next(&of(view), &nodes), Err(Against::Drains), "a member");
        }
        let waits = |view| Of {
            waits: true,
            ..of(view)
        };
        assert_eq!(next(&waits(&give), &nodes), Err(Against::Waits));
        assert_eq!(next(&waits(&take), &nodes), Ok(Some(Step::Take)));
        assert_eq!(next(&waits(&lead), &nodes), Ok(Some(Step::Lead)));
        let mut draining = nodes.clone();
        draining.leaves = set(&[6]);
        draining.is_draining = true;
        assert_eq!(next(&of(&give), &draining), Err(Against::Drains));
        assert_eq!(next(&of(&take), &draining), Ok(Some(Step::Take)));
        assert_eq!(next(&of(&lead), &draining), Err(Against::Drains));
        draining.is_draining = false;
        assert_eq!(next(&of(&give), &draining), Ok(Some(Step::Give)), "evicted");
        let short = view(&[1, 2], &[3, 4, 5]);
        assert_eq!(next(&of(&short), &nodes), Err(Against::Another));
    }

    /// At most twice the average of the votes, and three times that of the shards that are led.
    #[test]
    fn no_fast_node_is_buried() {
        let mut nodes = nodes(&[1, 4]);
        let view = view(&[1, 2, 3], &[4, 5]);
        nodes.votes = (1..=6).map(|n| (n, 2)).collect();
        nodes.votes.insert(4, 3);
        // 13 votes of 6 nodes: one more makes 4, of at most 4.33.
        assert_eq!(next(&of(&view), &nodes), Ok(Some(Step::Give)));
        nodes.votes.insert(4, 4);
        assert_eq!(next(&of(&view), &nodes), Err(Against::NoRoom));
        nodes.votes.clear();
        assert!(nodes.may_vote_more(4), "one is always allowed");
        nodes.leads = [(1, 5), (4, 1)].into();
        assert!(nodes.may_lead_more(4));
        assert!(!nodes.may_lead_more(1));
        nodes.leads = [(2, 4), (4, 1)].into();
        assert!(nodes.may_lead_more(4), "2 of at most 2.5");
        nodes.leads = [(2, 2), (4, 1)].into();
        assert!(!nodes.may_lead_more(4), "2 of at most 1.5");
    }

    #[test]
    fn who_can_be_done_without_gives_up_its_vote() {
        let nodes = nodes(&[1, 4]);
        let mut view = view(&[1, 2, 3, 4, 5], &[6]);
        let all = set(&[1, 2, 3, 4, 5]);
        assert_eq!(
            who_gives_up(&view, &nodes, &all).first(),
            Some(&5),
            "the highest id"
        );
        view.matched.insert(3, 9);
        assert_eq!(
            who_gives_up(&view, &nodes, &all).first(),
            Some(&3),
            "behind"
        );
        let without = set(&[1, 3, 4, 5]);
        assert_eq!(
            who_gives_up(&view, &nodes, &without).first(),
            Some(&2),
            "no base"
        );
        // Who was chosen may go also when another one is behind by now.
        let may = |view: &_, n| may_give_up(view, &nodes, &all, n);
        assert_eq!(
            [1, 2, 3, 4, 5, 6].map(|n| may(&view, n)),
            [false, true, true, false, true, false]
        );
        view.voters = set(&[1, 2, 3, 4]);
        // Without 3 only 1 and 4 of three would be left with it, without 2 as well.
        assert_eq!(who_gives_up(&view, &nodes, &set(&[1, 4])).first(), Some(&3));
        assert_eq!(who_gives_up(&view, &nodes, &set(&[1, 3])).first(), Some(&2));
        assert_eq!(who_gives_up(&view, &nodes, &set(&[1])).first(), None);
        view.leader = Some(3);
        view.voters = set(&[1, 3, 4]);
        assert_eq!(who_gives_up(&view, &nodes, &all).first(), None, "it leads");
    }

    /// Nobody votes before it has the base, and who has all that is committed (`I-SF3`) goes first.
    #[test]
    fn a_fast_learner_that_has_all_gets_the_vote() {
        let mut nodes = nodes(&[1, 4, 5]);
        let mut view = view(&[1, 2, 3], &[4, 5, 6]);
        let all = set(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(who_gets_it(&view, &nodes, &all), Some(4));
        nodes.votes = [(1, 9), (4, 2), (5, 1)].into();
        assert_eq!(who_gets_it(&view, &nodes, &all), Some(5), "fewer votes");
        assert_eq!(who_gets_it(&view, &nodes, &set(&[1, 4])), Some(4));
        assert!(has_all(&view, 5));
        view.matched.insert(5, 9);
        assert!(!has_all(&view, 5) && !has_all(&view, 7));
        assert_eq!(who_gets_it(&view, &nodes, &all), Some(4), "5 is behind");
        assert_eq!(who_gets_it(&view, &nodes, &set(&[1, 5])), Some(5));
        let may = |n| may_get_it(&view, &nodes, &all, n);
        assert_eq!(
            [1, 2, 3, 4, 5, 6].map(may),
            [false, false, false, true, true, false]
        );
        view.learners = set(&[6]);
        assert_eq!(who_gets_it(&view, &nodes, &all), None, "slow");
    }

    #[test]
    fn the_setting_overrules_the_kernel() {
        // On no disk at all.
        let nowhere = std::path::Path::new("/proc");
        assert_eq!(is_fast(None, Some(nowhere)), Ok(None));
        assert_eq!(is_fast(Some(" FAST"), Some(nowhere)), Ok(Some(true)));
        assert_eq!(is_fast(Some("slow"), None), Ok(Some(false)));
        assert!(is_fast(Some("ssd"), None).is_err());
    }

    #[test]
    fn a_node_says_what_it_is() {
        for fast in [None, Some(true), Some(false)] {
            let here = Here::new(fast, false, u32::MAX);
            std::thread::sleep(Duration::from_millis(1));
            let says = here.says();
            assert_eq!(says.fast, fast);
            assert_eq!(says.takes_part, fast.is_some());
            assert_eq!(
                OfVotes::from_proto(says.disk(), says.takes_part),
                Some(says)
            );
        }
        assert!(
            !Here::new(Some(true), false, 1).says().takes_part,
            "just started"
        );
        assert!(
            !Here::new(Some(true), true, u32::MAX).says().takes_part,
            "off"
        );
        assert_eq!(OfVotes::from_proto(Disk::Unspecified, false), None);
    }
}
