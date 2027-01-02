//! Which nodes there are: one live source for the whole process.
//!
//! Whoever needs to know asks [`ClusterNodes`] each time and keeps no list of
//! its own. A list that was taken once is wrong as soon as the cluster has
//! another node, and nothing says so.
//!
//! There are two questions, and no method that gives just "the nodes":
//!
//! - [`ClusterNodes::who_can_have`]: who can have something, or has to be asked or
//!   told. These are all.
//! - [`ClusterNodes::who_may_get`]: who may get something new, such as a piece of a
//!   chunk, a seat in a shard, or a client.
//!
//! Until nodes can join, both are the nodes of `KISEKI_RAFT_PEERS`. A node that
//! was evicted is still among them, until the setting no longer names it and
//! the process starts again. Whoever must leave it out asks the control plane
//! for the evicted nodes as well.
//!
//! An answer is a look at one moment. It does not change while somebody holds
//! it, so what has to fit together is taken from one answer: the nodes and the
//! form of a new chunk, for example. To ask costs a read lock that is free but
//! for the moment of a change, and a reference count. Nothing is copied, and no
//! lock is held afterwards, so it is fine on every write and across an `await`.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use crate::locks::LockOrDie;

/// Where the services of one node are, each as `host:port`. `None`: nobody said, and
/// it could not be worked out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeAddresses {
    /// Its Raft groups.
    pub raft: String,
    /// What other nodes forward to: the control plane and the audit log.
    pub admin: Option<String>,
    /// Its data services: where a stream is passed on to.
    pub data: Option<String>,
    /// The pieces of chunks.
    pub fabric: Option<String>,
    /// Its S3 service, for a redirect.
    pub s3: Option<String>,
    /// Its pNFS data server.
    pub ds: Option<String>,
    /// Its metrics.
    pub metrics: Option<String>,
}

/// The nodes at one moment, in the order of their numbers.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Nodes {
    ids: Vec<u64>,
    raft: BTreeMap<u64, String>,
    at: BTreeMap<u64, NodeAddresses>,
}

impl Nodes {
    fn of(at: BTreeMap<u64, NodeAddresses>) -> Self {
        Self {
            ids: at.keys().copied().collect(),
            raft: at.iter().map(|(id, at)| (*id, at.raft.clone())).collect(),
            at,
        }
    }

    /// Their numbers, ascending.
    #[must_use]
    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    /// The Raft address of each.
    #[must_use]
    pub fn raft(&self) -> &BTreeMap<u64, String> {
        &self.raft
    }

    /// Where `node` is, if it is one of them.
    #[must_use]
    pub fn get(&self, node: u64) -> Option<&NodeAddresses> {
        self.at.get(&node)
    }

    /// Each with where it is.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &NodeAddresses)> {
        self.at.iter().map(|(id, at)| (*id, at))
    }

    /// Whether `node` is one of them.
    #[must_use]
    pub fn contains(&self, node: u64) -> bool {
        self.at.contains_key(&node)
    }

    /// How many there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether there is none. So it is on a node that was given no list: it is by itself.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// The live source. A clone is the same source.
#[derive(Clone, Debug, Default)]
pub struct ClusterNodes(Arc<RwLock<Arc<Nodes>>>);

impl ClusterNodes {
    /// These nodes, until [`Self::replace`] says otherwise.
    #[must_use]
    pub fn new(nodes: BTreeMap<u64, NodeAddresses>) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(Nodes::of(nodes)))))
    }

    /// Who can have something, or has to be asked or told: all nodes.
    #[must_use]
    pub fn who_can_have(&self) -> Arc<Nodes> {
        self.now()
    }

    /// Who may get something new. Today these are all nodes. When nodes can join, one that
    /// is not done with it is not among them.
    #[must_use]
    pub fn who_may_get(&self) -> Arc<Nodes> {
        self.now()
    }

    fn now(&self) -> Arc<Nodes> {
        Arc::clone(&self.0.read().lock_or_die("cluster_nodes"))
    }

    /// From now on these are the nodes. Only tests call it until the control plane's log
    /// has a list of the nodes (ADR-035, step J2 of the join): then applying a change of that
    /// list does.
    pub fn replace(&self, nodes: BTreeMap<u64, NodeAddresses>) {
        let nodes = Arc::new(Nodes::of(nodes));
        *self.0.write().lock_or_die("cluster_nodes") = nodes;
    }
}

/// Nodes of which only the Raft address is known.
impl From<BTreeMap<u64, String>> for ClusterNodes {
    fn from(raft: BTreeMap<u64, String>) -> Self {
        let at = |raft| NodeAddresses {
            raft,
            ..NodeAddresses::default()
        };
        Self::new(raft.into_iter().map(|(id, raft)| (id, at(raft))).collect())
    }
}

/// See above.
impl From<&BTreeMap<u64, String>> for ClusterNodes {
    fn from(raft: &BTreeMap<u64, String>) -> Self {
        raft.clone().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ids: &[u64]) -> BTreeMap<u64, NodeAddresses> {
        let one = |id: &u64| NodeAddresses {
            raft: format!("n{id}:9300"),
            ..NodeAddresses::default()
        };
        ids.iter().map(|id| (*id, one(id))).collect()
    }

    #[test]
    fn whoever_asks_again_gets_the_nodes_there_are_now() {
        let nodes = ClusterNodes::new(at(&[3, 1, 2]));
        let reader = nodes.clone();
        let before = reader.who_can_have();
        assert_eq!(before.ids(), [1, 2, 3]);
        nodes.replace(at(&[1, 2, 3, 4]));
        assert_eq!(before.ids(), [1, 2, 3], "an answer does not change");
        for now in [reader.who_can_have(), reader.who_may_get()] {
            assert_eq!((now.ids(), now.len()), (&[1, 2, 3, 4][..], 4));
            assert_eq!(now.raft()[&4], "n4:9300");
            assert_eq!(now.get(4).map(|at| at.raft.as_str()), Some("n4:9300"));
            assert!(now.contains(4) && !now.contains(5) && !now.is_empty());
        }
    }

    /// What a hot path pays: no list is copied.
    #[test]
    fn to_ask_copies_nothing() {
        let nodes = ClusterNodes::new(at(&[1, 2, 3]));
        assert!(Arc::ptr_eq(&nodes.who_may_get(), &nodes.who_may_get()));
        assert!(ClusterNodes::default().who_can_have().is_empty());
    }
}
