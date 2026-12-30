//! When a member stands for election.
//!
//! openraft's election timer asks whether this node is a voter in the
//! membership that it has, and not whether that membership means the disk that
//! it has. A member that lost its disk gets the group's log from its start when
//! it is taken in again. Until it is through, its membership can be one from
//! before the loss, in which it is a voter, and a majority of that one's voters
//! may lack what was acknowledged since. Its own vote for itself is no request,
//! so no other member gets to refuse it.
//!
//! Every membership that names the new disk is later than the change that took
//! the old member out, which was committed by members that forgot nothing. From
//! there on this node forgets nothing either.

use std::io::Cursor;
use std::sync::Arc;

use openraft::error::Fatal;
use openraft::rt::WatchReceiver;
use openraft::storage::{RaftLogStorage, RaftStateMachine};
use openraft::{Config, Membership, Raft, RaftNetworkFactory, RaftTypeConfig};

use crate::disk_id::DiskId;
use crate::node::KisekiNode;

/// [`Raft::new`] for `node`, which keeps its log on `disk`. It stands for
/// election once its membership names it with that disk. `None`: it keeps
/// nothing, and stands as openraft has it.
///
/// # Errors
/// The Raft did not start.
pub async fn open<C, SM, LS, N>(
    (node, disk): (u64, Option<DiskId>),
    config: Arc<Config>,
    network: N,
    log: LS,
    state: SM,
) -> Result<Raft<C, SM>, Fatal<C>>
where
    C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
    SM: RaftStateMachine<C>,
    LS: RaftLogStorage<C>,
    N: RaftNetworkFactory<C>,
{
    let Some(disk) = disk else {
        return Raft::new(node, config, network, log, state).await;
    };
    let config = Config {
        enable_elect: false,
        ..(*config).clone()
    };
    let raft = Raft::new(node, Arc::new(config), network, log, state).await?;
    tokio::spawn(stand_when_named(raft.clone(), node, disk));
    Ok(raft)
}

/// Whether the member may stand now: its own membership says that it votes, with this disk.
pub(crate) fn may<C, SM>(raft: &Raft<C, SM>, node: u64, disk: Option<&DiskId>) -> bool
where
    C: RaftTypeConfig<NodeId = u64, Node = KisekiNode>,
    SM: RaftStateMachine<C>,
{
    let metrics = raft.metrics();
    let now = metrics.borrow_watched();
    let members = now.membership_config.membership();
    let votes = members.voter_ids().any(|id| id == node);
    let me = members.get_node(&node);
    votes && disk.is_none_or(|disk| me.is_some_and(|me| me.disk == Some(*disk)))
}

/// Whether the voters that `node` has in its log cannot be relied on yet: a change of them is half
/// made, or it lost its `disk` and has got no further than what was before that, or it does not know
/// of any voter yet. Until this is over the group may need every other voter.
#[must_use]
pub fn voters_change(
    members: &Membership<u64, KisekiNode>,
    node: u64,
    disk: Option<DiskId>,
) -> bool {
    let me = members.get_node(&node);
    members.get_joint_config().len() != 1 || me.is_some_and(|me| me.disk != disk)
}

/// Whether `node`, with this `disk`, counts for what the group commits, and no change of the
/// voters is half made.
#[must_use]
pub fn votes(members: &Membership<u64, KisekiNode>, node: u64, disk: Option<DiskId>) -> bool {
    members.voter_ids().any(|id| id == node) && !voters_change(members, node, disk)
}

/// Once is enough. What names this disk follows a committed change, and is
/// never taken back to what was before that.
async fn stand_when_named<C, SM>(raft: Raft<C, SM>, node: u64, disk: DiskId)
where
    C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
    SM: RaftStateMachine<C>,
{
    let mut metrics = raft.metrics();
    loop {
        let named = {
            let now = metrics.borrow_watched();
            let me = now.membership_config.membership().get_node(&node);
            me.is_some_and(|me| me.disk == Some(disk))
        };
        if named {
            raft.runtime_config().elect(true);
            return;
        }
        if metrics.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While a node with a new disk gets the log from its start, it has the voters from before, among
    /// them itself. Who believed that stopped another node too early, and the group stood still.
    #[test]
    fn voters_from_before_a_disk_was_lost_are_no_answer() {
        let [old, new] = [(); 2].map(|()| {
            let dir = tempfile::tempdir().unwrap();
            Some(DiskId::of(dir.path()).unwrap())
        });
        let members = |voters: &[&[u64]], of_two: Option<DiskId>| {
            let node = |disk| KisekiNode::new("somewhere").on_disk(disk);
            let nodes = [(1, node(old)), (2, node(of_two)), (3, node(old))];
            let voters = voters.iter().map(|ids| ids.iter().copied().collect());
            Membership::new(voters.collect(), std::collections::BTreeMap::from(nodes)).unwrap()
        };
        let before = members(&[&[1, 2, 3]], old);
        assert!(!voters_change(&before, 2, old));
        assert!(voters_change(&before, 2, new), "it lost that disk");
        assert!(!voters_change(&members(&[&[1, 3]], new), 2, new), "not yet");
        assert!(voters_change(&members(&[&[1, 3], &[1, 2, 3]], new), 2, new));
        assert!(!voters_change(&members(&[&[1, 2, 3]], new), 2, new));
        assert!(!voters_change(&members(&[&[1, 2, 3]], None), 2, None));

        assert!(votes(&before, 2, old));
        assert!(!votes(&before, 2, new), "with the disk that it lost");
        assert!(!votes(&members(&[&[1, 3]], new), 2, new));
        assert!(!votes(&members(&[&[1, 3], &[1, 2, 3]], new), 2, new));
        assert!(votes(&members(&[&[1, 2, 3]], new), 2, new));
    }

    /// A member that has just started knows nobody, which is not that all is well.
    #[test]
    fn a_member_that_knows_no_voter_yet_waits() {
        let nobody = Membership::default();
        let dir = tempfile::tempdir().unwrap();
        let disk = Some(DiskId::of(dir.path()).unwrap());
        assert!(voters_change(&nobody, 2, disk));
        assert!(!votes(&nobody, 2, disk));
        assert!(!votes(&nobody, 2, None));
    }
}
