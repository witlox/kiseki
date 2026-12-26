//! Which disk each other node has, as it says itself.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

use kiseki_common::ids::ShardId;

use crate::begin::standing;
use crate::disk_id::DiskId;
use crate::node::KisekiNode;

/// What the other nodes answered last time they were asked. A leader compares
/// it with the membership of a group, to find the members that lost their disk.
#[derive(Clone, Debug, Default)]
pub struct PeerDisks(Arc<RwLock<BTreeMap<u64, Option<DiskId>>>>);

impl PeerDisks {
    /// Ask `others` once, about a group that they are likely to have open. A
    /// node that does not answer now has said nothing: what it said before can
    /// be about a disk that it no longer has.
    pub async fn ask(
        &self,
        others: &BTreeMap<u64, String>,
        group: ShardId,
        tls: Option<&Arc<rustls::ClientConfig>>,
    ) {
        let one = |(id, addr): (&u64, &String)| {
            let (id, addr) = (*id, addr.clone());
            async move { Some((id, standing(&addr, group, tls).await.ok()?.disk)) }
        };
        let answers = futures::future::join_all(others.iter().map(one)).await;
        let mut known = self.0.write().unwrap_or_else(PoisonError::into_inner);
        *known = answers.into_iter().flatten().collect();
    }

    /// The nodes that answered.
    #[must_use]
    pub fn answered(&self) -> BTreeSet<u64> {
        let known = self.0.read().unwrap_or_else(PoisonError::into_inner);
        known.keys().copied().collect()
    }

    /// `node` at `addr` as a member with the disk that it has. `None` if it
    /// did not answer.
    #[must_use]
    pub fn member(&self, node: u64, addr: &str) -> Option<KisekiNode> {
        let known = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let disk = *known.get(&node)?;
        Some(KisekiNode::new(addr).on_disk(disk))
    }

    /// Those of `members` that have another disk than the membership says.
    #[must_use]
    pub fn lost<'a>(
        &self,
        members: impl IntoIterator<Item = (&'a u64, &'a KisekiNode)>,
    ) -> BTreeSet<u64> {
        let known = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let other = |(id, node): (&u64, &KisekiNode)| {
            let now = known.get(id)?;
            (*now != node.disk).then_some(*id)
        };
        members.into_iter().filter_map(other).collect()
    }

    /// Note what `node` said.
    #[doc(hidden)]
    pub fn note(&self, node: u64, disk: Option<DiskId>) {
        let mut known = self.0.write().unwrap_or_else(PoisonError::into_inner);
        known.insert(node, disk);
    }
}
