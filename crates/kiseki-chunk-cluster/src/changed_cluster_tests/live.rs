//! A cluster that gets another node, or loses one, while its nodes run.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses};

use super::*;
use crate::{FabricPeers, ForNew};

const FIVE: [u64; 5] = [1, 2, 3, 4, 5];

fn list(ids: &[u64]) -> BTreeMap<u64, NodeAddresses> {
    let at = |id: &u64| NodeAddresses {
        fabric: Some(format!("n{id}:9150")),
        ..NodeAddresses::default()
    };
    ids.iter().map(|id| (*id, at(id))).collect()
}

impl Cluster {
    /// How node `me` reaches the others, whoever they are.
    fn live_peers(&self, me: u64, nodes: &ClusterNodes) -> FabricPeers {
        let all = self.peers(&(1..=self.nodes.len() as u64).collect::<Vec<_>>());
        FabricPeers::following(nodes.clone(), me, move |id, _| {
            all.get(usize::try_from(id).unwrap() - 1).map(Arc::clone)
        })
    }

    fn live_store(
        &self,
        me: u64,
        nodes: &ClusterNodes,
        rows: &Arc<PlacementOverrides>,
    ) -> ClusteredChunkStore {
        let cfg = ClusterCfg::new(tenant(), "default").with_self_node_id(me);
        let local = Arc::clone(&self.node(me).local);
        ClusteredChunkStore::following(local, self.live_peers(me, nodes), nodes.clone(), cfg)
            .with_placement_overrides(Arc::clone(rows))
    }

    /// The nodes that have a piece of `id`, each with which.
    async fn who_has(&self, id: &ChunkId) -> Vec<(u64, u32)> {
        let mut has = Vec::new();
        for (node, n) in self.nodes.iter().zip(1..) {
            for index in (0..6).chain([WHOLE_COPY]) {
                if !node.local.fragment_sets(id, index).await.is_empty() {
                    has.push((n, index));
                }
            }
        }
        has
    }
}

/// Written by node 1, and then until all have their pieces: a write is answered before.
async fn write(cluster: &Cluster, store: &ClusteredChunkStore, chunk: &Envelope, pieces: usize) {
    let (id, place) = (chunk.chunk_id, store.stored(&chunk.chunk_id).placement);
    let written = store.write_chunk_at(chunk.clone(), "default", &place).await;
    written.expect("written");
    for _ in 0..200 {
        // The writer has a record of an EC chunk, and that is no piece.
        let has = cluster.who_has(&id).await;
        if place
            .iter()
            .filter(|n| has.iter().any(|(m, _)| m == *n))
            .count()
            == pieces
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{:?} has {:?}", place, cluster.who_has(&id).await);
}

/// The sixth node gets fragments of new chunks at once. What was stored before is where it was,
/// although no row in the index says so, and is found there.
#[tokio::test]
async fn new_chunks_go_to_a_sixth_node_and_old_ones_are_found() {
    let cluster = Cluster::new(6);
    let (nodes, rows) = (ClusterNodes::new(list(&FIVE)), no_rows(&FIVE));
    let store = cluster.live_store(1, &nodes, &rows);
    let (old, new) = (chunk(1), chunk(2));
    write(&cluster, &store, &old, 3).await;
    let held = cluster.who_has(&old.chunk_id).await;
    assert!(held
        .iter()
        .all(|(n, _)| place(&old.chunk_id, &FIVE).contains(n)));

    nodes.replace(list(&SIX));
    write(&cluster, &store, &new, 6).await;
    let (id, want) = (new.chunk_id, place(&new.chunk_id, &SIX));
    for (node, index) in want.iter().zip(0..) {
        let has = cluster.node(*node).local.fragment_sets(&id, index).await;
        assert!(!has.is_empty(), "node {node} has fragment {index}");
    }

    // Node 2 has not applied the row of the new chunk yet.
    let reader = cluster.live_store(2, &nodes, &rows);
    reads(&reader, &old).await;
    reads(&reader, &new).await;
    // And with the row.
    rows.row(owner(1), id, Some(&want));
    reads(&reader, &new).await;
}

/// Six fragments do not go to five nodes: the form changes with the nodes.
#[tokio::test]
async fn with_five_nodes_left_a_new_chunk_is_three_copies() {
    let cluster = Cluster::new(6);
    let (nodes, rows) = (ClusterNodes::new(list(&SIX)), no_rows(&SIX));
    let store = cluster.live_store(1, &nodes, &rows);
    let (old, new) = (chunk(3), chunk(4));
    write(&cluster, &store, &old, 6).await;
    nodes.replace(list(&FIVE));
    write(&cluster, &store, &new, 3).await;
    cluster.away(&[6]);
    let reader = cluster.live_store(2, &nodes, &rows);
    reads(&reader, &old).await;
    reads(&reader, &new).await;
}

/// The scrub asks a node that came later, and copies to it.
#[tokio::test]
async fn the_scrub_sees_a_node_that_came_later() {
    let cluster = Cluster::new(4);
    let nodes = ClusterNodes::new(list(&THREE));
    let peers = cluster.live_peers(1, &nodes);
    let own = cluster.peers(&[1]).pop();
    let oracle = FabricAvailabilityOracle::following(peers.clone())
        .with_local(1, Arc::clone(&cluster.node(1).local));
    let repairer = FabricRepairer::following(peers).with_own(1, own);
    let chunk = chunk(5);
    let id = chunk.chunk_id;
    let written = cluster.node(1).local.write_chunk(chunk, "default").await;
    written.unwrap();

    let refused = repairer.repair(tenant(), id, 1, 4).await.unwrap_err();
    assert!(refused.contains("peer 4 unknown"), "{refused}");
    nodes.replace(list(&[1, 2, 3, 4]));
    repairer.repair(tenant(), id, 1, 4).await.expect("copied");
    assert_eq!(
        oracle.check_replicas(id, &[1, 2, 4]).await,
        [true, false, true]
    );
}

/// The connections to the others go on when a node comes, and when one leaves. One that is at
/// another address is connected to anew.
#[test]
fn a_node_that_stays_keeps_its_connection() {
    let cluster = Cluster::new(4);
    let nodes = ClusterNodes::new(list(&THREE));
    let (made, all) = (Arc::new(AtomicUsize::new(0)), cluster.peers(&[1, 2, 3, 4]));
    let count = Arc::clone(&made);
    let peers = FabricPeers::following(nodes.clone(), 1, move |id, _| {
        count.fetch_add(1, Ordering::SeqCst);
        all.get(usize::try_from(id).unwrap() - 1).map(Arc::clone)
    });
    let now = || peers.now().all().len();
    assert_eq!((now(), now(), made.load(Ordering::SeqCst)), (2, 2, 2));
    nodes.replace(list(&[1, 2, 3, 4]));
    assert_eq!((now(), made.load(Ordering::SeqCst)), (3, 3));
    nodes.replace(list(&[1, 2, 4]));
    assert_eq!((now(), made.load(Ordering::SeqCst)), (2, 3));
    assert!(peers.now().get(3).is_none() && peers.now().get(1).is_none());
    let mut moved = list(&[1, 2, 4]);
    moved.get_mut(&2).unwrap().fabric = Some("elsewhere:9150".into());
    nodes.replace(moved);
    assert_eq!((now(), made.load(Ordering::SeqCst)), (2, 4));
}

/// An answer does not mix two moments.
#[test]
fn the_nodes_and_the_form_of_a_new_chunk_go_together() {
    let nodes = ClusterNodes::new(list(&SIX));
    let now = ForNew::now(&nodes);
    nodes.replace(list(&FIVE));
    assert_eq!(now.place(&ChunkId([9; 32])), place(&ChunkId([9; 32]), &SIX));
    assert_eq!(now.form, defaults_for(6));
    let later = ForNew::now(&nodes);
    assert_eq!((later.nodes(), later.form), (&FIVE[..], defaults_for(5)));
    assert!(!later.is_alone());
}
