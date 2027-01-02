//! What this crate takes from the live list of nodes
//! ([`kiseki_common::cluster_nodes`]): how a new chunk is stored, and how the other nodes
//! are reached.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses, Nodes};
use kiseki_common::ids::ChunkId;
use kiseki_common::locks::LockOrDie;

use crate::defaults::{defaults_for, ClusterDurabilityDefaults};
use crate::peer::FabricPeer;

/// How a chunk is stored that is new now, and where. Both are from one look at the nodes: six
/// fragments do not go to five nodes.
#[derive(Clone, Debug)]
pub struct ForNew {
    nodes: Arc<Nodes>,
    /// Its form.
    pub form: ClusterDurabilityDefaults,
}

impl ForNew {
    /// As the cluster is now.
    #[must_use]
    pub fn now(nodes: &ClusterNodes) -> Self {
        let nodes = nodes.who_may_get();
        let form = defaults_for(nodes.len());
        Self { nodes, form }
    }

    /// The nodes that `chunk` goes to. Of an EC chunk the `i`th gets fragment `i`.
    #[must_use]
    pub fn place(&self, chunk: &ChunkId) -> Vec<u64> {
        crate::placement::pick_placement(chunk, self.nodes.ids(), usize::from(self.form.copies))
    }

    /// Whether this node is by itself. Then its chunks are here, whatever its number is.
    #[must_use]
    pub fn is_alone(&self) -> bool {
        self.nodes.len() <= 1
    }

    /// The nodes, ascending.
    #[must_use]
    pub fn nodes(&self) -> &[u64] {
        self.nodes.ids()
    }
}

/// The number in the name of a peer: `node-7`, or `p7` in tests.
fn number_of(name: &str) -> Option<u64> {
    let number = name.strip_prefix("node-").or(name.strip_prefix('p'));
    number.and_then(|n| n.parse().ok())
}

/// The other nodes at one moment, as this one reaches them.
pub struct Peers {
    all: Vec<Arc<dyn FabricPeer>>,
    by_id: HashMap<u64, Arc<dyn FabricPeer>>,
}

impl Peers {
    fn of(all: Vec<Arc<dyn FabricPeer>>) -> Self {
        let mut by_id = HashMap::with_capacity(all.len());
        for peer in &all {
            if let Some(id) = number_of(peer.name()) {
                by_id.entry(id).or_insert_with(|| Arc::clone(peer));
            }
        }
        Self { all, by_id }
    }

    /// All of them.
    #[must_use]
    pub fn all(&self) -> &[Arc<dyn FabricPeer>] {
        &self.all
    }

    /// How to reach `node`. `None`: this node has no way to.
    #[must_use]
    pub fn get(&self, node: u64) -> Option<&Arc<dyn FabricPeer>> {
        self.by_id.get(&node)
    }
}

/// How another node is reached. `None`: it cannot be, and the reason was logged.
type Reach = Box<dyn Fn(u64, &NodeAddresses) -> Option<Arc<dyn FabricPeer>> + Send + Sync>;

struct Following {
    nodes: ClusterNodes,
    me: u64,
    reach: Reach,
    /// The peers that were made last, and of which nodes.
    made: RwLock<(Arc<Nodes>, Arc<Peers>)>,
}

#[derive(Clone)]
enum Source {
    Fixed(Arc<Peers>),
    Live(Arc<Following>),
}

/// The other nodes of the cluster. A clone is the same source, with the same connections.
#[derive(Clone)]
pub struct FabricPeers(Source);

impl FabricPeers {
    /// Always these.
    #[must_use]
    pub fn fixed(peers: Vec<Arc<dyn FabricPeer>>) -> Self {
        Self(Source::Fixed(Arc::new(Peers::of(peers))))
    }

    /// All nodes but `me`, each as `reach` says. A node that stays where it is keeps its
    /// connection when another one comes or goes.
    #[must_use]
    pub fn following(
        nodes: ClusterNodes,
        me: u64,
        reach: impl Fn(u64, &NodeAddresses) -> Option<Arc<dyn FabricPeer>> + Send + Sync + 'static,
    ) -> Self {
        let none = (Arc::new(Nodes::default()), Arc::new(Peers::of(Vec::new())));
        let following = Self(Source::Live(Arc::new(Following {
            nodes,
            me,
            reach: Box::new(reach),
            made: RwLock::new(none),
        })));
        drop(following.now());
        following
    }

    /// As they are now.
    #[must_use]
    pub fn now(&self) -> Arc<Peers> {
        match &self.0 {
            Source::Fixed(peers) => Arc::clone(peers),
            Source::Live(live) => live.now(),
        }
    }
}

impl Following {
    fn now(&self) -> Arc<Peers> {
        {
            let made = self.made.read().lock_or_die("fabric_peers");
            if Arc::ptr_eq(&made.0, &self.nodes.who_can_have()) {
                return Arc::clone(&made.1);
            }
        }
        let mut made = self.made.write().lock_or_die("fabric_peers");
        // Asked under the lock: of two that come here, the last leaves the newest.
        let nodes = self.nodes.who_can_have();
        if !Arc::ptr_eq(&made.0, &nodes) {
            let (before, had) = &*made;
            let of = |(id, at): (u64, &NodeAddresses)| {
                let stays = before.get(id).is_some_and(|old| old.fabric == at.fabric);
                let kept = had.get(id).filter(|_| stays).map(Arc::clone);
                kept.or_else(|| (self.reach)(id, at))
            };
            let others = nodes.iter().filter(|(id, _)| *id != self.me);
            let peers = Arc::new(Peers::of(others.filter_map(of).collect()));
            *made = (nodes, peers);
        }
        Arc::clone(&made.1)
    }
}
