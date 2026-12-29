//! How a Raft group begins.
//!
//! A group must begin once. The member that begins it may be one that lost its
//! disk, and then its own empty log says nothing: the group may be there, and
//! have acknowledged writes. So the others are asked first
//! (`specs/escalations/2026-12-24-a-voter-that-lost-its-disk-still-votes.md`).

use std::collections::BTreeMap;
use std::io::{self, Cursor};
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::ShardId;
use openraft::storage::RaftStateMachine;
use openraft::{Raft, RaftTypeConfig};
use serde::{Deserialize, Serialize};

use crate::disk_id::DiskId;
use crate::node::KisekiNode;
use crate::tcp_transport::{cluster_client_tls, rpc_call, STANDING_TAG};

/// What a node answers when it is asked about a group that it has open.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Standing {
    /// The disk it keeps its groups on.
    pub disk: Option<DiskId>,
    /// It has a vote or a log entry of this group.
    pub has_group: bool,
}

/// How long one attempt to begin a group waits for the others.
const ASK_FOR: Duration = Duration::from_secs(2);
const ASK_AGAIN: Duration = Duration::from_millis(50);

/// Ask the node at `addr` about `group`.
///
/// # Errors
/// It does not answer, or has not opened the group.
pub async fn standing(
    addr: &str,
    group: ShardId,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> io::Result<Standing> {
    let installed = tls.is_none().then(cluster_client_tls).flatten();
    let tls = tls.or(installed.as_ref());
    let ask = rpc_call(addr, group, STANDING_TAG, tls, &());
    let late = |_| io::Error::from(io::ErrorKind::TimedOut);
    tokio::time::timeout(Duration::from_secs(1), ask)
        .await
        .map_err(late)?
}

/// Who begins a group, and what it knows.
pub struct Beginner<'a> {
    /// The group.
    pub group: ShardId,
    /// This node.
    pub node: u64,
    /// This node's disk.
    pub disk: Option<DiskId>,
    /// All voters that the group begins with, this node among them.
    pub voters: &'a BTreeMap<u64, String>,
    /// The disks that the members had when the group was made, if that is
    /// known. A node that still has the same one was never in the group while
    /// its log is empty.
    pub made_on: Option<&'a BTreeMap<u64, DiskId>>,
    /// For the calls to the others, if not the one that is installed.
    pub tls: Option<&'a Arc<rustls::ClientConfig>>,
}

/// Two of these nodes that are said to have the same address.
#[must_use]
pub fn share_an_address(nodes: &BTreeMap<u64, String>) -> Option<(u64, u64)> {
    let mut at = BTreeMap::new();
    let mut nodes = nodes.iter();
    nodes.find_map(|(id, addr)| at.insert(addr, *id).map(|other| (other, *id)))
}

impl Beginner<'_> {
    /// Begin the group, if that is safe now. One attempt, of a few seconds at
    /// most. A group that has begun stays as it is.
    ///
    /// # Errors
    /// It cannot begin yet: too few of the others answered. Or it must not:
    /// one of them has the group, and takes this node in again.
    pub async fn begin<C, SM>(&self, raft: &Raft<C, SM>) -> io::Result<()>
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>,
        SM: RaftStateMachine<C>,
    {
        if raft.is_initialized().await.map_err(io::Error::other)? {
            return Ok(());
        }
        let answers = self.ask().await;
        let members = self.members(&answers).map_err(io::Error::other)?;
        match raft.initialize(members).await {
            Ok(()) => Ok(()),
            // Somebody else's first entry came meanwhile.
            Err(_) if raft.is_initialized().await.unwrap_or(false) => Ok(()),
            Err(e) => Err(io::Error::other(e)),
        }
    }

    /// The members that the group begins with, given what the others said.
    fn members(
        &self,
        answers: &BTreeMap<u64, Standing>,
    ) -> Result<BTreeMap<u64, KisekiNode>, String> {
        let group = self.group.0;
        // One node would have two votes, and a write that it alone has would count as two copies.
        if let Some((one, other)) = share_an_address(self.voters) {
            return Err(format!("nodes {one} and {other} have the same address"));
        }
        if let Some((id, _)) = answers.iter().find(|(_, a)| a.has_group) {
            return Err(format!("node {id} has group {group} already"));
        }
        let made_on = |id: &u64| self.made_on.and_then(|disks| disks.get(id).copied());
        // One that lost its disk does not know whether it had the group.
        let knows = |(id, a): &(&u64, &Standing)| made_on(id).is_none_or(|d| a.disk == Some(d));
        let know = answers.iter().filter(knows).count();
        let others = self.voters.keys().filter(|id| **id != self.node).count();
        let silent = others.saturating_sub(know);
        // A node that keeps nothing never knows better.
        let new = self.disk.is_none() || made_on(&self.node) == self.disk;
        let majority = know + 1 > self.voters.len() / 2;
        if silent > 0 && !(new && majority) {
            return Err(format!("group {group}: {silent} members cannot tell"));
        }
        // One that lost its disk since, or that nobody knows a disk of, is
        // closed until the group has taken it in.
        let disk = |id: &u64| {
            if *id == self.node {
                self.disk
            } else {
                made_on(id).or_else(|| answers.get(id).and_then(|a| a.disk))
            }
        };
        // Two addresses may lead to one node, and the first check does not see that.
        let mut seen = std::collections::HashMap::new();
        for id in self.voters.keys() {
            if let Some(other) = disk(id).and_then(|on| seen.insert(on, *id)) {
                return Err(format!("nodes {other} and {id} have the same disk"));
            }
        }
        let member = |(id, addr): (&u64, &String)| (*id, KisekiNode::new(addr).on_disk(disk(id)));
        Ok(self.voters.iter().map(member).collect())
    }

    async fn ask(&self) -> BTreeMap<u64, Standing> {
        let until = tokio::time::Instant::now() + ASK_FOR;
        let others = self.voters.iter().filter(|(id, _)| **id != self.node);
        let asked = others.map(|(id, addr)| self.ask_one(*id, addr, until));
        let answers = futures::future::join_all(asked).await;
        answers.into_iter().flatten().collect()
    }

    async fn ask_one(
        &self,
        node: u64,
        addr: &str,
        until: tokio::time::Instant,
    ) -> Option<(u64, Standing)> {
        loop {
            match standing(addr, self.group, self.tls).await {
                Ok(answer) => return Some((node, answer)),
                Err(_) if tokio::time::Instant::now() < until => {
                    tokio::time::sleep(ASK_AGAIN).await;
                }
                Err(e) => {
                    tracing::debug!(node, group = %self.group.0, error = %e, "no answer");
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disks() -> [DiskId; 4] {
        [(); 4].map(|()| DiskId::of(tempfile::tempdir().unwrap().path()).unwrap())
    }

    /// What node 1 of three makes of the others' answers.
    fn begins(
        disk: DiskId,
        made_on: Option<&BTreeMap<u64, DiskId>>,
        answers: &[(u64, Standing)],
    ) -> Option<Vec<Option<DiskId>>> {
        let voters = (1..=3).map(|n| (n, format!("node-{n}"))).collect();
        let beginner = Beginner {
            group: ShardId(uuid::Uuid::from_u128(7)),
            node: 1,
            disk: Some(disk),
            voters: &voters,
            made_on,
            tls: None,
        };
        let members = beginner.members(&answers.iter().copied().collect()).ok()?;
        Some(members.into_values().map(|m| m.disk).collect())
    }

    fn says(disk: DiskId, has_group: bool) -> Standing {
        Standing {
            disk: Some(disk),
            has_group,
        }
    }

    #[test]
    fn a_group_begins_once() {
        let [one, two, three, other] = disks();
        let made: BTreeMap<u64, DiskId> = [(1, one), (2, two), (3, three)].into();
        let named = Some(vec![Some(one), Some(two), Some(three)]);
        let all = [(2, says(two, false)), (3, says(three, false))];
        for made_on in [None, Some(&made)] {
            assert_eq!(begins(one, made_on, &all), named);
            let one_has_it = [(2, says(two, false)), (3, says(three, true))];
            assert_eq!(begins(one, made_on, &one_has_it), None);
            assert_eq!(begins(one, made_on, &[(3, says(three, true))]), None);
            assert_eq!(begins(one, made_on, &[]), None, "no majority");
        }
        // The silent one may have the group, with writes of this node's old
        // disk in it.
        assert_eq!(begins(one, None, &all[..1]), None);
        assert_eq!(begins(other, Some(&made), &all[..1]), None);
        // It was away when the group was made, and has lost nothing.
        assert_eq!(begins(one, Some(&made), &all[..1]), named);
    }

    #[test]
    fn no_node_is_two_voters() {
        let [one, two, three, _] = disks();
        let begins = |addrs: [&str; 3], on: [DiskId; 2]| {
            let voters = (1..).zip(addrs.map(str::to_owned)).collect();
            let beginner = Beginner {
                group: ShardId(uuid::Uuid::from_u128(7)),
                node: 1,
                disk: Some(one),
                voters: &voters,
                made_on: None,
                tls: None,
            };
            let answers = [(2, says(on[0], false)), (3, says(on[1], false))];
            beginner
                .members(&answers.into())
                .map(|members| members.len())
        };
        assert_eq!(begins(["a:1", "b:1", "a:2"], [two, three]), Ok(3));
        for twice in [
            ["a:1", "a:1", "c:1"],
            ["a:1", "b:1", "b:1"],
            ["a:1", "b:1", "a:1"],
        ] {
            assert!(begins(twice, [two, three]).is_err(), "{twice:?}");
        }
        // Two names of one machine.
        for on in [[two, two], [one, three], [two, one]] {
            assert!(begins(["a:1", "b:1", "c:1"], on).is_err(), "{on:?}");
        }
    }

    /// A member that lost its disk since the group was made cannot say that
    /// the group has not begun, and is not named by its new disk.
    #[test]
    fn a_new_disk_knows_of_no_group() {
        let [one, two, three, other] = disks();
        let made: BTreeMap<u64, DiskId> = [(1, one), (2, two), (3, three)].into();
        let lost = (2, says(other, false));
        assert_eq!(begins(one, Some(&made), &[lost]), None, "no majority");
        let named = Some(vec![Some(one), Some(two), Some(three)]);
        let third = (3, says(three, false));
        assert_eq!(begins(one, Some(&made), &[lost, third]), named);
    }
}
