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
use openraft::{Config, Raft, RaftNetworkFactory, RaftTypeConfig};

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
