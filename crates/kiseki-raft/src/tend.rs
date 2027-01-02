//! A group whose voters are fixed: it begins once, takes a member that lost its
//! disk in again, and takes the vote of one that has left the cluster.
//!
//! A shard's leader does the same for its shard, with more to look after
//! (`kiseki-server`'s drain driver).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use kiseki_common::ids::ShardId;
use openraft::rt::WatchReceiver;
use openraft::storage::RaftStateMachine;
use openraft::{ChangeMembers, Raft, RaftTypeConfig};

use crate::begin::Beginner;
use crate::disk_id::DiskId;
use crate::node::KisekiNode;
use crate::peer_disks::PeerDisks;

/// A group and this node's part in it.
#[derive(Clone)]
pub struct Tended {
    /// The group.
    pub group: ShardId,
    /// This node.
    pub node: u64,
    /// This node's disk.
    pub disk: Option<DiskId>,
    /// All its voters, this node among them.
    pub voters: BTreeMap<u64, String>,
    /// This node is the one that begins it.
    pub begins: bool,
    /// Where this node keeps which voters the group had ([`Seats`]).
    pub seats: Option<PathBuf>,
    /// For calls to the others, if not the one that is installed.
    pub tls: Option<Arc<rustls::ClientConfig>>,
    /// Who has left the cluster for good.
    pub left: Left,
}

/// The nodes that have left the cluster for good (ADR-035: they are evicted), as this node knows.
/// Whoever finds out notes it here, and every group that shares it acts on it.
#[derive(Clone, Debug, Default)]
pub struct Left(Arc<RwLock<BTreeSet<u64>>>);

impl Left {
    /// All of them.
    pub fn note(&self, nodes: BTreeSet<u64>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = nodes;
    }

    /// As last noted.
    #[must_use]
    pub fn nodes(&self) -> BTreeSet<u64> {
        let nodes = self.0.read().unwrap_or_else(PoisonError::into_inner);
        nodes.clone()
    }
}

/// Every voter that this node has seen in the group, durably. A group with
/// fixed voters loses one only by its disk or with its node ([`Left`]), so any
/// other one that is missing is to come back, whoever leads by then. A node that
/// is configured and was never a voter is not among them: a cluster that grows
/// does not change these groups.
struct Seats {
    path: Option<PathBuf>,
    voters: BTreeSet<u64>,
}

impl Seats {
    fn open(path: Option<PathBuf>) -> io::Result<Self> {
        let kept = path.as_ref().map(std::fs::read);
        let voters = match kept {
            Some(Ok(bytes)) => postcard::from_bytes(&bytes).map_err(io::Error::other)?,
            Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => BTreeSet::new(),
        };
        Ok(Self { path, voters })
    }

    fn add(&mut self, voters: &BTreeSet<u64>) -> io::Result<()> {
        if voters.is_subset(&self.voters) {
            return Ok(());
        }
        let all: BTreeSet<u64> = self.voters.union(voters).copied().collect();
        if let Some(path) = &self.path {
            let bytes = postcard::to_stdvec(&all).map_err(io::Error::other)?;
            kiseki_common::durable_file::replace(path, &bytes)?;
        }
        self.voters = all;
        Ok(())
    }
}

/// The voters that a group had, as this node has kept them at `path`
/// ([`Tended::seats`]).
///
/// # Errors
/// They cannot be read.
pub fn seats(path: PathBuf) -> io::Result<BTreeSet<u64>> {
    Ok(Seats::open(Some(path))?.voters)
}

/// One change of a group's members.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Change {
    /// It lost its disk or has left the cluster, and goes.
    Remove(u64),
    /// It is no member, and becomes a learner.
    Add(u64),
    /// It has what the leader has, and becomes a voter.
    Promote(u64),
}

/// How a leader sees its group.
#[derive(Default)]
struct Seen {
    voters: BTreeSet<u64>,
    learners: BTreeSet<u64>,
    /// Members that have another disk than the membership says.
    lost: BTreeSet<u64>,
    /// Learners that have what the leader has.
    caught_up: BTreeSet<u64>,
    /// Nodes whose disk is known now.
    answered: BTreeSet<u64>,
    /// Who has left the cluster, the leader not among them.
    left: BTreeSet<u64>,
    /// Those of them that have ended.
    ended: BTreeSet<u64>,
    /// Those of them that have had the time to end.
    overdue: BTreeSet<u64>,
}

/// An evicted node that did not answer for so long has ended. It gives itself ten seconds, and
/// one question that is not answered says nothing.
const ENDED_AFTER: Duration = Duration::from_secs(15);

/// How long an evicted node votes at most. One that is started again and again never stays away
/// for [`ENDED_AFTER`].
const VOTES_ON_FOR: Duration = Duration::from_secs(60);

/// Since when the leader knows of each node that has left, and when that answered last.
#[derive(Default)]
struct Leaving(BTreeMap<u64, (Instant, Instant)>);

impl Leaving {
    fn look(&mut self, now: Instant, left: &BTreeSet<u64>, answered: &BTreeSet<u64>) {
        self.0.retain(|node, _| left.contains(node));
        for node in left {
            let (_, last) = self.0.entry(*node).or_insert((now, now));
            if answered.contains(node) {
                *last = now;
            }
        }
    }

    fn ended(&self, now: Instant) -> BTreeSet<u64> {
        let silent = |(_, last): &(Instant, Instant)| now.duration_since(*last) >= ENDED_AFTER;
        let them = self.0.iter().filter(|(_, at)| silent(at));
        them.map(|(node, _)| *node).collect()
    }

    fn overdue(&self, now: Instant) -> BTreeSet<u64> {
        let long = |(since, _): &(Instant, Instant)| now.duration_since(*since) >= VOTES_ON_FOR;
        let them = self.0.iter().filter(|(_, at)| long(at));
        them.map(|(node, _)| *node).collect()
    }
}

/// The next change, so that `seats` are the voters again. One at a time: a
/// second member goes only when the first one is back.
///
/// A node that has left keeps its seat until it has ended: until then it hands over its last
/// audit records, which only a voter may (D32a). One that lost its seat while it was cut off
/// becomes a learner: it hears here that it was evicted.
fn next(seen: &Seen, seats: &BTreeSet<u64>) -> Option<Change> {
    if let Some(node) = seen.learners.intersection(&seen.lost).next() {
        return Some(Change::Remove(*node));
    }
    for node in &seen.left {
        let (votes, learns) = (seen.voters.contains(node), seen.learners.contains(node));
        let ended = seen.ended.contains(node);
        if (votes && (ended || seen.overdue.contains(node))) || (learns && ended) {
            return Some(Change::Remove(*node));
        }
        if !votes && !learns && seen.answered.contains(node) {
            return Some(Change::Add(*node));
        }
    }
    let missing = || {
        seats
            .difference(&seen.voters)
            .filter(|n| !seen.left.contains(n))
    };
    let add = missing().find(|n| !seen.learners.contains(n) && seen.answered.contains(n));
    // One whose disk is not known now may have lost it: it would vote as the member it was.
    let may_vote = |n: &u64| seen.caught_up.contains(n) && seen.answered.contains(n);
    let promote = missing().find(|node| may_vote(node));
    if let Some(change) = add
        .map(|node| Change::Add(*node))
        .or(promote.map(|node| Change::Promote(*node)))
    {
        return Some(change);
    }
    if let Some(node) = seen.voters.intersection(&seen.lost).next() {
        // Without a majority that lost nothing no change can be committed.
        let sound = seen.voters.difference(&seen.lost).count();
        return (sound * 2 > seen.voters.len()).then_some(Change::Remove(*node));
    }
    None
}

const EVERY: Duration = Duration::from_secs(1);
/// A change that is not committed by then may still be. The next look at the
/// group says.
const CHANGE_WITHIN: Duration = Duration::from_secs(10);

impl Tended {
    /// Begin the group if this node is to, and look after it from then on. A
    /// group of one has begun when this returns. Any other one does both in the
    /// background, until this node's Raft of it has stopped.
    ///
    /// # Errors
    /// A group of one did not begin, or [`Self::seats`] cannot be read.
    pub async fn start<C, SM>(self, raft: Raft<C, SM>) -> io::Result<()>
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
        SM: RaftStateMachine<C>,
    {
        let seats = Seats::open(self.seats.clone())?;
        if self.voters.len() > 1 {
            tokio::spawn(self.tend(raft, seats));
        } else if self.begins {
            self.beginner().begin(&raft).await?;
        }
        Ok(())
    }

    async fn tend<C, SM>(self, raft: Raft<C, SM>, mut seats: Seats)
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
        SM: RaftStateMachine<C>,
    {
        if self.begins && !self.begin(&raft).await {
            return;
        }
        let mut others = self.voters.clone();
        others.remove(&self.node);
        let disks = PeerDisks::default();
        let mut leaving = Leaving::default();
        while raft.is_initialized().await.is_ok() {
            tokio::time::sleep(EVERY).await;
            let voters = raft.metrics().borrow_watched().membership_config.clone();
            if let Err(e) = seats.add(&voters.membership().voter_ids().collect()) {
                tracing::warn!(group = %self.group.0, error = %e, "group: its voters are not noted");
                continue;
            }
            if !raft.is_leader() {
                leaving = Leaving::default();
                continue;
            }
            disks.ask(&others, self.group, self.tls.as_ref()).await;
            leaving.look(Instant::now(), &self.left.nodes(), &disks.answered());
            let finished = tokio::time::timeout(CHANGE_WITHIN, finish_change(&raft)).await;
            if !matches!(finished, Ok(Ok(false))) {
                tracing::warn!(group = %self.group.0, ?finished, "group: finishing a change of its members");
                continue;
            }
            let Some(change) = self.look(&raft, &disks, &seats, &leaving) else {
                continue;
            };
            let changed = tokio::time::timeout(CHANGE_WITHIN, self.make(&raft, &disks, &change));
            let changed = changed.await.unwrap_or(Err("not committed in time".into()));
            tracing::warn!(group = %self.group.0, ?change, ?changed, "group: a member lost its disk or has left");
        }
    }

    fn look<C, SM>(
        &self,
        raft: &Raft<C, SM>,
        disks: &PeerDisks,
        seats: &Seats,
        leaving: &Leaving,
    ) -> Option<Change>
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
        SM: RaftStateMachine<C>,
    {
        let mut left = self.left.nodes();
        // It ends by itself, and another one leads.
        left.remove(&self.node);
        let now = raft.metrics().borrow_watched().clone();
        let membership = now.membership_config.membership();
        if membership.get_joint_config().len() > 1 {
            return None;
        }
        let applied = now.last_applied.as_ref().map(openraft::LogId::index);
        let matched = now.replication.iter().flatten();
        let caught_up =
            matched.filter(|(_, at)| at.as_ref().map(openraft::LogId::index) >= applied);
        let voters: BTreeSet<u64> = membership.voter_ids().collect();
        let nodes = membership.nodes();
        let seen = Seen {
            learners: nodes
                .map(|(id, _)| *id)
                .filter(|id| !voters.contains(id))
                .collect(),
            lost: disks.lost(membership.nodes()),
            caught_up: caught_up.map(|(id, _)| *id).collect(),
            answered: disks.answered(),
            ended: leaving.ended(Instant::now()),
            overdue: leaving.overdue(Instant::now()),
            left,
            voters,
        };
        next(&seen, &seats.voters)
    }

    fn beginner(&self) -> Beginner<'_> {
        Beginner {
            group: self.group,
            node: self.node,
            disk: self.disk,
            voters: &self.voters,
            made_on: None,
            tls: self.tls.as_ref(),
        }
    }

    /// `false`: this node's Raft of the group has stopped.
    async fn begin<C, SM>(&self, raft: &Raft<C, SM>) -> bool
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
        SM: RaftStateMachine<C>,
    {
        let mut told = String::new();
        while let Err(e) = self.beginner().begin(raft).await {
            if raft.is_initialized().await.is_err() {
                return false;
            }
            let why = e.to_string();
            if why != told {
                tracing::warn!(group = %self.group.0, why, "group: it does not begin yet");
                told = why;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        true
    }

    async fn make<C, SM>(
        &self,
        raft: &Raft<C, SM>,
        disks: &PeerDisks,
        change: &Change,
    ) -> Result<(), String>
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
        SM: RaftStateMachine<C>,
    {
        let one = |node: &u64| BTreeSet::from([*node]);
        let made = match change {
            Change::Add(node) => {
                let addr = self.voters.get(node).ok_or("it is not configured")?;
                let member = disks.member(*node, addr);
                let member = member.ok_or("it does not answer")?;
                raft.add_learner(*node, member, false).await
            }
            Change::Promote(node) => {
                let voter = ChangeMembers::AddVoterIds(one(node));
                raft.change_membership(voter, true).await
            }
            Change::Remove(node) => {
                let voters = raft.metrics().borrow_watched().clone();
                let voters = voters.membership_config.membership().voter_ids();
                let gone = if voters.into_iter().any(|voter| voter == *node) {
                    ChangeMembers::RemoveVoters(one(node))
                } else {
                    ChangeMembers::RemoveNodes(one(node))
                };
                raft.change_membership(gone, false).await
            }
        };
        made.map(|_| ()).map_err(|e| e.to_string())
    }
}

/// Finish a change of the members that has been half made. openraft makes one
/// in two steps, and the second is sent by whoever asked for the change: if
/// they stopped waiting, or led no longer, the group stays between the two, and
/// needs a majority of its old members and of its new ones. Leader only.
/// `false`: there was nothing to finish.
///
/// A voter that the change takes the vote of stays as a learner, as nobody knows here whether it
/// was to leave (ADR-030, "votes leave slow disks"). If it was, whoever wanted that removes the
/// learner. Until then a member that is gone can hold up the pruning of the log.
///
/// # Errors
/// The change was not committed. The first step may not be yet, either.
pub async fn finish_change<C, SM>(raft: &Raft<C, SM>) -> Result<bool, String>
where
    C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
    SM: RaftStateMachine<C>,
{
    let now = raft.metrics().borrow_watched().membership_config.clone();
    if now.membership().get_joint_config().len() < 2 {
        return Ok(false);
    }
    let nothing_more = ChangeMembers::AddVoterIds(BTreeSet::new());
    let made = raft.change_membership(nothing_more, true).await;
    made.map(|_| true).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[u64]) -> BTreeSet<u64> {
        ids.iter().copied().collect()
    }

    /// A voter that lost its disk goes, comes back as a learner, and votes
    /// once it has caught up.
    #[test]
    fn a_lost_member_is_taken_in_again() {
        let mut seen = Seen {
            voters: set(&[1, 2, 3]),
            ..Seen::default()
        };
        assert_eq!(next(&seen, &set(&[1, 2, 3])), None);
        seen.lost = set(&[3]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), Some(Change::Remove(3)));
        seen.voters = set(&[1, 2]);
        seen.lost = set(&[]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), None, "it does not answer");
        seen.answered = set(&[2, 3]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), Some(Change::Add(3)));
        seen.learners = set(&[3]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), None, "it has not caught up");
        seen.caught_up = set(&[2, 3]);
        seen.answered = set(&[2]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), None, "its disk is not known");
        seen.answered = set(&[2, 3]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), Some(Change::Promote(3)));
        // It loses the new disk as well.
        seen.lost = set(&[3]);
        assert_eq!(next(&seen, &set(&[1, 2, 3])), Some(Change::Remove(3)));
    }

    /// A node that is configured later is no member that is missing, and one
    /// that is missing is known after a restart.
    #[test]
    fn a_seat_is_kept_for_who_had_it() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Seats::open(Some(dir.path().join("group.voters"))).unwrap();
        open().add(&set(&[1, 2, 3])).unwrap();
        let mut seats = open();
        seats.add(&set(&[1, 2])).unwrap();
        let seen = Seen {
            voters: set(&[1, 2]),
            answered: set(&[2, 3]),
            ..Seen::default()
        };
        assert_eq!(next(&seen, &open().voters), Some(Change::Add(3)));
        // One that this node sees for the first time does not take its place.
        seats.add(&set(&[1, 2, 5])).unwrap();
        assert_eq!(open().voters, set(&[1, 2, 3, 5]));
        seats = open();
        let seen = Seen {
            voters: set(&[1, 2, 3, 5]),
            learners: set(&[4]),
            caught_up: set(&[4]),
            ..Seen::default()
        };
        assert_eq!(next(&seen, &seats.voters), None);
    }

    /// A node that was evicted keeps its vote until it ends, and is no member from then on. The
    /// others keep their seats.
    #[test]
    fn a_node_that_has_left_gives_up_its_seat() {
        let seats = set(&[1, 2, 3, 4]);
        let mut seen = Seen {
            voters: set(&[1, 2, 3, 4]),
            answered: set(&[2, 3, 4]),
            left: set(&[4]),
            ..Seen::default()
        };
        assert_eq!(next(&seen, &seats), None, "it still answers");
        seen.answered = set(&[2, 3]);
        assert_eq!(next(&seen, &seats), None, "one answer that is missing");
        seen.ended = set(&[4]);
        assert_eq!(next(&seen, &seats), Some(Change::Remove(4)));
        seen.voters = set(&[1, 2, 3]);
        assert_eq!(next(&seen, &seats), None);
        // It was cut off, and does not know yet. It gets no vote again.
        seen.answered = set(&[2, 3, 4]);
        seen.ended = set(&[]);
        assert_eq!(next(&seen, &seats), Some(Change::Add(4)));
        seen.learners = set(&[4]);
        seen.overdue = set(&[4]);
        seen.caught_up = set(&[2, 3, 4]);
        assert_eq!(next(&seen, &seats), None);
        seen.answered = set(&[2, 3]);
        seen.ended = set(&[4]);
        assert_eq!(next(&seen, &seats), Some(Change::Remove(4)));
        seen.learners = set(&[]);
        // Another one that lost its disk comes back beside it.
        seen.voters = set(&[1, 2]);
        seen.answered = set(&[2, 3]);
        assert_eq!(next(&seen, &seats), Some(Change::Add(3)));
    }

    /// One question without an answer is not the end of a node, and one that is started again and
    /// again does not vote for ever.
    #[test]
    fn who_has_left_ends_by_silence_or_by_time() {
        let (left, start) = (set(&[4, 5]), Instant::now());
        let at = |secs| start + Duration::from_secs(secs);
        let mut leaving = Leaving::default();
        leaving.look(start, &left, &set(&[4, 5]));
        leaving.look(at(14), &left, &set(&[]));
        assert_eq!(leaving.ended(at(14)), set(&[]));
        leaving.look(at(14), &left, &set(&[5]));
        assert_eq!(leaving.ended(at(15)), set(&[4]));
        for secs in (20..=60).step_by(10) {
            assert_eq!(leaving.overdue(at(secs - 1)), set(&[]), "{secs}");
            leaving.look(at(secs), &left, &set(&[5]));
        }
        assert_eq!(leaving.ended(at(60)), set(&[4]));
        assert_eq!(leaving.overdue(at(60)), set(&[4, 5]));
        let seen = Seen {
            voters: set(&[1, 2, 3, 5]),
            answered: set(&[2, 3, 5]),
            overdue: leaving.overdue(at(60)),
            left,
            ..Seen::default()
        };
        assert_eq!(next(&seen, &set(&[1, 2, 3])), Some(Change::Remove(5)));
    }

    /// One member is out and down. Another one that loses its disk does not
    /// wait for it.
    #[test]
    fn a_member_that_is_down_holds_up_no_other() {
        let seen = Seen {
            voters: set(&[1, 2, 3, 4]),
            lost: set(&[4]),
            answered: set(&[2, 3, 4]),
            ..Seen::default()
        };
        let seats = set(&[1, 2, 3, 4, 5]);
        assert_eq!(next(&seen, &seats), Some(Change::Remove(4)));
    }

    #[test]
    fn a_group_that_lost_half_is_left_alone() {
        for (voters, lost) in [(&[1, 2][..], &[2][..]), (&[1, 2, 3], &[2, 3])] {
            let seen = Seen {
                voters: set(voters),
                lost: set(lost),
                ..Seen::default()
            };
            assert_eq!(next(&seen, &set(voters)), None, "{voters:?}");
        }
    }
}
