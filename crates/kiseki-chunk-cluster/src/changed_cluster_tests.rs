//! Clusters that got more nodes, or others, since a chunk was stored (I-L5).
//! Every node has the store that ships, behind the handlers that ship.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use kiseki_chunk::{
    AsyncChunkOps, ChunkError, FragmentSet, Held, PersistentChunkStore, StoredSet, WHOLE_COPY,
};
use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_common::placement_overrides::PlacementOverrides;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::envelope::Envelope;

use crate::peer::{FabricPeer, FabricPeerError, ResealStep, Resealed};
use crate::scrub::{FragmentAvailabilityOracle, Repairer};
use crate::scrub_adapters::{FabricAvailabilityOracle, FabricRepairer};
use crate::server::ClusterChunkServer;
use crate::{defaults_for, pick_placement, ClusterCfg, ClusteredChunkStore};

mod live;
mod resealed;

const LEN: usize = 512;

struct Node {
    local: Arc<dyn AsyncChunkOps>,
    server: ClusterChunkServer,
}

struct Peer {
    name: String,
    id: u64,
    node: Arc<Node>,
    away: Arc<Mutex<HashSet<u64>>>,
    /// Who was asked for a fragment, in this order.
    asked: Arc<Mutex<Vec<u64>>>,
    /// Who was asked whether it has a chunk, and keeps it for that.
    told: Arc<Mutex<Vec<u64>>>,
    refuses: Arc<Mutex<HashSet<u64>>>,
}

impl Peer {
    fn reach(&self) -> Result<(), FabricPeerError> {
        if self.away.lock().unwrap().contains(&self.id) {
            return Err(FabricPeerError::Unavailable("away".into()));
        }
        Ok(())
    }
}

fn answer<T>(result: Result<T, ChunkError>) -> Result<T, FabricPeerError> {
    result.map_err(|e| match e {
        ChunkError::NotFound(_) => FabricPeerError::NotFound,
        e => FabricPeerError::Unavailable(e.to_string()),
    })
}

#[async_trait::async_trait]
impl FabricPeer for Peer {
    fn name(&self) -> &str {
        &self.name
    }
    async fn put_fragment(
        &self,
        _id: ChunkId,
        index: u32,
        _tenant: OrgId,
        pool: String,
        envelope: Envelope,
    ) -> Result<bool, FabricPeerError> {
        self.reach()?;
        let put = self.node.server.handle_put_fragment(index, pool, envelope);
        answer(put.await)
    }
    async fn get_fragment(
        &self,
        id: ChunkId,
        index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, FabricPeerError> {
        self.asked.lock().unwrap().push(self.id);
        self.reach()?;
        answer(self.node.server.handle_get_fragment(id, index, set).await)
    }
    async fn delete_fragment(
        &self,
        id: ChunkId,
        index: u32,
        _tenant: OrgId,
    ) -> Result<bool, FabricPeerError> {
        self.reach()?;
        answer(self.node.server.handle_delete_fragment(id, index).await)
    }
    async fn fragment_sets(
        &self,
        id: ChunkId,
        index: u32,
    ) -> Result<Vec<StoredSet>, FabricPeerError> {
        self.told.lock().unwrap().push(self.id);
        self.reach()?;
        Ok(self.node.server.handle_fragment_sets(id, index).await)
    }
    async fn reseal(&self, step: ResealStep) -> Result<Resealed, FabricPeerError> {
        self.reach()?;
        let keep = matches!(step, ResealStep::Keep { .. });
        if keep && self.refuses.lock().unwrap().contains(&self.id) {
            return Err(FabricPeerError::Unavailable("its disk is broken".into()));
        }
        answer(self.node.server.handle_reseal(step).await)
    }
}

struct Cluster {
    nodes: Vec<Arc<Node>>,
    away: Arc<Mutex<HashSet<u64>>>,
    asked: Arc<Mutex<Vec<u64>>>,
    told: Arc<Mutex<Vec<u64>>>,
    /// These keep no part that is sealed again, and say that they do.
    refuses: Arc<Mutex<HashSet<u64>>>,
    /// Under which epoch a node seals.
    seals: Arc<Mutex<HashMap<u64, u64>>>,
    dir: tempfile::TempDir,
}

fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(1))
}

fn owner(shard: u128) -> (ShardId, OrgId) {
    (ShardId(uuid::Uuid::from_u128(shard)), tenant())
}

impl Cluster {
    fn new(n: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let seals = Arc::<Mutex<HashMap<u64, u64>>>::default();
        let node = |i: usize| {
            let at = dir.path().join(i.to_string());
            std::fs::create_dir(&at).unwrap();
            let store = PersistentChunkStore::init(&at.join("device"), &at.join("meta"), 64 << 20);
            let local = kiseki_chunk::arc_async(store.unwrap());
            let (its, id) = (Arc::clone(&seals), i as u64 + 1);
            let server = ClusterChunkServer::new(Arc::clone(&local), "default")
                .with_seals_under(Arc::new(move || its.lock().unwrap().get(&id).copied()));
            Arc::new(Node { local, server })
        };
        Self {
            nodes: (0..n).map(node).collect(),
            away: Arc::default(),
            asked: Arc::default(),
            told: Arc::default(),
            refuses: Arc::default(),
            seals,
            dir,
        }
    }

    fn node(&self, id: u64) -> &Arc<Node> {
        &self.nodes[usize::try_from(id - 1).unwrap()]
    }

    fn peers(&self, ids: &[u64]) -> Vec<Arc<dyn FabricPeer>> {
        let peer = |id: &u64| {
            Arc::new(Peer {
                name: format!("node-{id}"),
                id: *id,
                node: Arc::clone(self.node(*id)),
                away: Arc::clone(&self.away),
                asked: Arc::clone(&self.asked),
                told: Arc::clone(&self.told),
                refuses: Arc::clone(&self.refuses),
            }) as Arc<dyn FabricPeer>
        };
        ids.iter().map(peer).collect()
    }

    /// The chunk store of node `id` in a cluster of the nodes `members`.
    fn store(
        &self,
        id: u64,
        members: &[u64],
        rows: &Arc<PlacementOverrides>,
    ) -> impl AsyncChunkOps {
        self.store_of(id, members, rows)
    }

    fn store_of(
        &self,
        id: u64,
        members: &[u64],
        rows: &Arc<PlacementOverrides>,
    ) -> ClusteredChunkStore {
        let form = defaults_for(members.len());
        let cfg = ClusterCfg::new(tenant(), "default")
            .with_ec_strategy(form.strategy)
            .with_min_acks(form.min_acks)
            .with_self_node_id(id)
            .with_cluster_nodes(members.to_vec());
        let others: Vec<u64> = members.iter().copied().filter(|m| *m != id).collect();
        let node = self.node(id);
        ClusteredChunkStore::new(Arc::clone(&node.local), self.peers(&others), cfg)
            .with_placement_overrides(Arc::clone(rows))
    }

    fn away(&self, ids: &[u64]) {
        *self.away.lock().unwrap() = ids.iter().copied().collect();
    }

    /// The bytes on the device of `id` that start with `part` are not what was
    /// written any more.
    fn rot(&self, id: u64, part: &[u8]) {
        use std::os::unix::fs::FileExt as _;
        let at = self.dir.path().join((id - 1).to_string()).join("device");
        let mut device = std::fs::File::options();
        let device = device.read(true).write(true).open(at).unwrap();
        let mut bytes = vec![0; 1 << 20];
        device.read_exact_at(&mut bytes, 0).unwrap();
        let at = bytes.windows(part.len()).position(|w| w == part);
        let at = at.expect("the bytes are on this device") as u64;
        device.write_all_at(&[!part[0]], at).unwrap();
    }
}

/// The index of a node that knows no rows yet.
fn no_rows(members: &[u64]) -> Arc<PlacementOverrides> {
    let (members, copies) = (members.to_vec(), defaults_for(members.len()).copies);
    Arc::new(PlacementOverrides::beside(move |c| {
        pick_placement(c, &members, usize::from(copies))
    }))
}

fn place(id: &ChunkId, members: &[u64]) -> Vec<u64> {
    let copies = usize::from(defaults_for(members.len()).copies);
    pick_placement(id, members, copies)
}

fn chunk(n: u8) -> Envelope {
    let byte = |b: usize| u8::try_from((b * 7 + usize::from(n)) & 0xff).unwrap();
    Envelope {
        chunk_id: ChunkId([n; 32]),
        ciphertext: (0..LEN).map(byte).collect(),
        auth_tag: [3; 16],
        nonce: [4; 12],
        system_epoch: KeyEpoch(1),
        tenant_epoch: None,
        tenant_wrapped_material: None,
    }
}

async fn reads(store: &impl AsyncChunkOps, chunk: &Envelope) {
    let read = store.read_chunk(&chunk.chunk_id, Some(LEN as u64)).await;
    let read = read.expect("readable");
    assert_eq!(read.ciphertext, chunk.ciphertext);
    assert_eq!(read.auth_tag, chunk.auth_tag);
}

const SIX: [u64; 6] = [1, 2, 3, 4, 5, 6];
const THREE: [u64; 3] = [1, 2, 3];

/// The writer of an EC chunk has fragment 0 and a record of the chunk. The
/// same fragment that another node sends is one that it has.
#[tokio::test]
async fn a_second_writer_finds_fragment_0_on_the_first() {
    let cluster = Cluster::new(6);
    let rows = no_rows(&SIX);
    let env = chunk(1);
    let at = place(&env.chunk_id, &SIX);
    let first = cluster.store(at[0], &SIX, &rows);
    first.write_chunk(env.clone(), "default").await.unwrap();
    cluster.away(&at[4..]);
    let second = cluster.store(at[1], &SIX, &rows);
    let written = second.write_chunk(env.clone(), "default").await;
    written.expect("four nodes have their fragments");
    reads(&second, &env).await;
}

/// Three nodes stored it, and it was deleted. Their copies are still there when
/// a cluster of six stores the same content, as fragments: a node has both.
#[tokio::test]
async fn content_that_was_deleted_is_stored_as_today() {
    let cluster = Cluster::new(6);
    let env = chunk(2);
    let old = cluster.store(1, &THREE, &no_rows(&THREE));
    old.write_chunk(env.clone(), "default").await.unwrap();

    let rows = no_rows(&SIX);
    rows.row(owner(1), env.chunk_id, Some(&place(&env.chunk_id, &THREE)));
    let new = cluster.store(1, &SIX, &rows);
    assert_eq!(new.is_held(&env.chunk_id).await, Held::Yes);
    rows.row(owner(1), env.chunk_id, None);
    assert_eq!(
        new.is_held(&env.chunk_id).await,
        Held::No,
        "not as fragments"
    );
    new.write_chunk(env.clone(), "default").await.unwrap();
    reads(&new, &env).await;
    for (i, id) in (0..).zip(place(&env.chunk_id, &SIX)) {
        let here = &cluster.node(id).local;
        assert!(here.holds_fragment(&env.chunk_id, i).await);
        let whole = here.holds_fragment(&env.chunk_id, WHOLE_COPY).await;
        assert_eq!(whole, THREE.contains(&id), "node {id}");
    }
}

/// The nodes of a dead row are gone. The content can be stored again.
#[tokio::test]
async fn a_dead_row_does_not_name_the_nodes_of_a_new_write() {
    let cluster = Cluster::new(9);
    let env = chunk(3);
    let old = cluster.store(1, &SIX, &no_rows(&SIX));
    old.write_chunk(env.clone(), "default").await.unwrap();
    let members = [4, 5, 6, 7, 8, 9];
    let rows = no_rows(&members);
    rows.row(owner(1), env.chunk_id, Some(&place(&env.chunk_id, &SIX)));
    rows.row(owner(1), env.chunk_id, None);
    let new = cluster.store(4, &members, &rows);
    new.write_chunk(env.clone(), "default").await.unwrap();
    reads(&new, &env).await;
}

/// The writer looks where the chunk belongs once, and its row says that. The
/// row that it goes by can come or go while it writes.
#[tokio::test]
async fn a_write_goes_where_its_row_will_say() {
    let cluster = Cluster::new(6);
    let rows = no_rows(&SIX);
    for (n, at) in [
        (4, place(&ChunkId([4; 32]), &THREE)),
        (5, place(&ChunkId([5; 32]), &SIX)),
    ] {
        let env = chunk(n);
        let other = if at.len() == 3 { &SIX[..] } else { &THREE[..] };
        rows.row(owner(1), env.chunk_id, Some(&place(&env.chunk_id, other)));
        let store = cluster.store(1, &SIX, &rows);
        let write = store.write_chunk_at(env.clone(), "default", &at);
        write.await.unwrap();
        assert_eq!(store.is_held_at(&env.chunk_id, &at).await, Held::Yes);
        assert_eq!(store.is_held(&env.chunk_id).await, Held::No, "elsewhere");
        rows.row(owner(1), env.chunk_id, Some(&at));
        reads(&store, &env).await;
    }
}

/// F-D7: the holders of a part of an open upload each count its time as an orphan. To hear from
/// enough of them that it is there is not enough to keep it at the others.
#[tokio::test]
async fn every_holder_is_asked_to_keep_a_chunk() {
    for n in [3, 6] {
        let cluster = Cluster::new(n);
        let members = &SIX[..n];
        let store = cluster.store(1, members, &no_rows(members));
        let env = chunk(5);
        store.write_chunk(env.clone(), "default").await.unwrap();
        // One that is away keeps nobody else from being asked.
        cluster.away(&[2]);
        cluster.told.lock().unwrap().clear();
        store.keep(&env.chunk_id, &[]).await;
        let mut told = cluster.told.lock().unwrap().clone();
        told.sort_unstable();
        assert_eq!(told, members[1..]);
    }
}

/// A node that has only fragments of a chunk, or the record of having written
/// it, stores a whole copy when it is sent one, and only then says that it has
/// one.
#[tokio::test]
async fn only_a_whole_copy_counts_as_one() {
    let cluster = Cluster::new(6);
    let env = chunk(6);
    let as_fragments = cluster.store(1, &SIX, &no_rows(&SIX));
    as_fragments
        .write_chunk(env.clone(), "default")
        .await
        .unwrap();
    let whole = |id: u64| {
        let local = Arc::clone(&cluster.node(id).local);
        async move { local.holds_fragment(&ChunkId([6; 32]), WHOLE_COPY).await }
    };
    let all = cluster.peers(&SIX);
    let oracle = FabricAvailabilityOracle::new(&all);
    let copies = oracle.check_replicas(env.chunk_id, &SIX).await;
    assert_eq!(copies, [false; 6], "one of them has fragment 0");

    // One other node can be reached, and two copies are a quorum.
    cluster.away(&[3, 4, 5, 6]);
    let store = cluster.store(1, &SIX, &no_rows(&SIX));
    let write = store.write_chunk_at(env.clone(), "default", &THREE);
    write.await.unwrap();
    assert!(whole(1).await && whole(2).await);
    let read = cluster.node(1).local.read_chunk(&env.chunk_id, None).await;
    assert_eq!(read.unwrap().ciphertext, env.ciphertext);

    // The repair brings the third a whole copy, and takes it from one.
    cluster.away(&[]);
    let copies = oracle.check_replicas(env.chunk_id, &THREE).await;
    assert_eq!(copies, [true, true, false]);
    let repairer = FabricRepairer::new(&all);
    let from_fragments = repairer.repair(tenant(), env.chunk_id, 4, 3).await;
    assert!(from_fragments.is_err(), "node 4 has no copy");
    assert!(!whole(3).await);
    repairer.repair(tenant(), env.chunk_id, 1, 3).await.unwrap();
    assert!(whole(3).await);
    let peer = &all[2];
    let copy = peer
        .get_fragment(env.chunk_id, WHOLE_COPY, None)
        .await
        .unwrap();
    assert_eq!(copy.ciphertext, env.ciphertext);
}

/// A deleted object is still there for a while. Who reads it meanwhile, or has
/// not heard of the deletion, goes on reading, though its row says nothing.
#[tokio::test]
async fn a_read_outlives_the_row() {
    let members: [&[u64]; 3] = [&THREE, &SIX, &[1, 2, 3, 4, 5, 6, 7]];
    for grown in members.windows(2) {
        let (before, now) = (grown[0], grown[1]);
        for n in 20..28 {
            let cluster = Cluster::new(now.len());
            let env = chunk(n);
            let old = cluster.store(1, before, &no_rows(before));
            old.write_chunk(env.clone(), "default").await.unwrap();
            let rows = no_rows(now);
            let at = place(&env.chunk_id, before);
            rows.row(owner(1), env.chunk_id, Some(&at));
            let last = *now.last().unwrap();
            let reader = cluster.store(last, now, &rows);
            reads(&reader, &env).await;
            rows.row(owner(1), env.chunk_id, None);
            reads(&reader, &env).await;
        }
    }
}

/// Two living rows say different places. A chunk is lost when it can be read
/// at neither.
#[tokio::test]
async fn a_read_tries_every_living_row() {
    let cluster = Cluster::new(6);
    let env = chunk(28);
    let old = cluster.store(1, &THREE, &no_rows(&THREE));
    old.write_chunk(env.clone(), "default").await.unwrap();
    let rows = no_rows(&SIX);
    let new = cluster.store(1, &SIX, &rows);
    new.write_chunk(env.clone(), "default").await.unwrap();
    // The computed place is in no index.
    rows.row(owner(1), env.chunk_id, Some(&[1, 2, 3]));
    for id in THREE {
        let copy = cluster.node(id).local.decrement_refcount(&env.chunk_id);
        copy.await.unwrap();
    }
    cluster.away(&[2, 3]);
    reads(&cluster.store(6, &SIX, &rows), &env).await;
    // Another row, of fragments that were moved.
    let moved = [6, 5, 4, 3, 2, 1];
    cluster.away(&[]);
    for id in SIX {
        let local = &cluster.node(id).local;
        local.delete_chunk_force(&env.chunk_id).await.unwrap();
    }
    let elsewhere = no_rows(&SIX);
    elsewhere.row(owner(1), env.chunk_id, Some(&moved));
    let new = cluster.store(1, &SIX, &elsewhere);
    new.write_chunk(env.clone(), "default").await.unwrap();
    rows.row(owner(2), env.chunk_id, Some(&moved));
    reads(&cluster.store(6, &SIX, &rows), &env).await;
}

/// The nodes that the row names are asked first.
#[tokio::test]
async fn a_whole_copy_is_looked_for_where_its_row_says() {
    let cluster = Cluster::new(9);
    let env = chunk(29);
    let old = cluster.store(8, &[7, 8, 9], &no_rows(&[7, 8, 9]));
    old.write_chunk(env.clone(), "default").await.unwrap();
    let members = [1, 2, 3, 4, 5, 6, 7, 8, 9];
    let rows = no_rows(&members);
    rows.row(owner(1), env.chunk_id, Some(&[9, 8, 7]));
    let reader = cluster.store(1, &members, &rows);
    cluster.asked.lock().unwrap().clear();
    reads(&reader, &env).await;
    assert_eq!(*cluster.asked.lock().unwrap(), [7]);
}

/// The same content after a rotation of the system key: the id stays, all else
/// is new.
fn sealed_again(chunk: &Envelope) -> Envelope {
    Envelope {
        ciphertext: chunk.ciphertext.iter().map(|b| b ^ 0xa5).collect(),
        auth_tag: [5; 16],
        nonce: [6; 12],
        system_epoch: KeyEpoch(2),
        ..chunk.clone()
    }
}

/// Deleted, and stored again under a new key.
#[tokio::test]
async fn nothing_of_a_deleted_chunk_is_in_a_new_one() {
    let cluster = Cluster::new(6);
    let store = cluster.store(1, &SIX, &no_rows(&SIX));
    let env = chunk(7);
    store.write_chunk(env.clone(), "default").await.unwrap();
    for node in SIX {
        let local = &cluster.node(node).local;
        local.delete_chunk_force(&env.chunk_id).await.unwrap();
    }
    assert!(store.read_chunk(&env.chunk_id, None).await.is_err());
    let again = sealed_again(&env);
    store.write_chunk(again.clone(), "default").await.unwrap();
    reads(&store, &again).await;
}

/// A second write of a chunk, under a new key, that does not reach all nodes.
/// If enough have it, it is the chunk. If not, the chunk is what it was.
#[tokio::test]
async fn a_write_under_a_new_key_makes_no_chunk_worse() {
    let env = chunk(8);
    let again = sealed_again(&env);
    let at = place(&env.chunk_id, &SIX);
    for away in 0..=5 {
        let cluster = Cluster::new(6);
        let writer = at[5];
        let store = cluster.store(writer, &SIX, &no_rows(&SIX));
        store.write_chunk(env.clone(), "default").await.unwrap();
        let away = &at[..away];
        cluster.away(away);
        let written = store.write_chunk(again.clone(), "default").await;
        let enough = away.len() <= 2;
        assert_eq!(written.is_ok(), enough, "{away:?}");
        cluster.away(&[]);
        assert_eq!(store.is_held(&env.chunk_id).await, Held::Yes);
        for reader in [writer, at[0]] {
            let store = cluster.store(reader, &SIX, &no_rows(&SIX));
            reads(&store, if enough { &again } else { &env }).await;
        }
        // The old key alone, on nodes that also have the new one.
        cluster.away(&at[4..5]);
        assert_eq!(store.is_held(&env.chunk_id).await, Held::Yes);
        reads(&store, if away.len() <= 1 { &again } else { &env }).await;
    }
}

/// Six fragments, three of each key, are not a chunk, and neither is held.
#[tokio::test]
async fn fragments_of_two_keys_do_not_make_a_chunk() {
    let cluster = Cluster::new(6);
    let store = cluster.store(1, &SIX, &no_rows(&SIX));
    let env = chunk(9);
    let parts = [env.clone(), sealed_again(&env)];
    for (i, node) in (0..).zip(place(&env.chunk_id, &SIX)) {
        let part = parts[usize::from(i % 2 == 0)].clone();
        let local = &cluster.node(node).local;
        local.write_fragment(i, part, "default").await.unwrap();
    }
    assert_eq!(store.is_held(&env.chunk_id).await, Held::No);
    let read = store.read_chunk(&env.chunk_id, Some(LEN as u64)).await;
    assert!(matches!(read, Err(ChunkError::ChunkLost)), "{read:?}");
}

/// The repair makes one set whole: with that set's fragments, on a node that
/// has one of the other set.
#[tokio::test]
async fn a_repair_goes_by_one_key() {
    let cluster = Cluster::new(6);
    let store = cluster.store(1, &SIX, &no_rows(&SIX));
    let (env, all) = (chunk(10), cluster.peers(&SIX));
    let again = sealed_again(&env);
    let at = place(&env.chunk_id, &SIX);
    // Two nodes have the old key only, and one of the others lost its fragment.
    store.write_chunk(env.clone(), "default").await.unwrap();
    cluster.away(&at[..2]);
    let store = cluster.store(at[5], &SIX, &no_rows(&SIX));
    store.write_chunk(again.clone(), "default").await.unwrap();
    cluster.away(&[]);
    let lost = &cluster.node(at[2]).local;
    lost.delete_fragment(&env.chunk_id, 2).await.unwrap();
    let part = crate::encode_for_placement(
        crate::EcStrategy::Ec { data: 4, parity: 2 },
        &again.ciphertext,
        &at,
    );
    let part = part.unwrap().swap_remove(2);
    let part = Envelope {
        ciphertext: part.bytes,
        ..again.clone()
    };
    lost.write_fragment(2, part, "default").await.unwrap();

    let oracle = FabricAvailabilityOracle::new(&all);
    let repairer = FabricRepairer::new(&all);
    let there = oracle.check(env.chunk_id, &at).await;
    assert_eq!(there, [true, true, false, true, true, true], "the old key");
    let form = defaults_for(6).strategy;
    let sources: Vec<(u64, u32)> = at.iter().copied().zip(0..).collect();
    let repair = repairer.repair_ec(tenant(), env.chunk_id, &sources, (at[2], 2), form, LEN);
    repair.await.unwrap();
    assert_eq!(oracle.check(env.chunk_id, &at).await, [true; 6]);
    // What was repaired is needed now.
    for node in [at[3], at[4]] {
        let local = &cluster.node(node).local;
        local.delete_chunk_force(&env.chunk_id).await.unwrap();
    }
    reads(&store, &env).await;
}

/// I-A8, ADR-009 §4: what the audit log's segments take is measured on every node that has a
/// piece, also of one that was brought there by a repair.
#[tokio::test]
async fn a_repaired_piece_of_a_segment_is_still_one() {
    for members in [&THREE[..], &SIX] {
        let cluster = Cluster::new(6);
        let env = chunk(50);
        let store = cluster.store(1, members, &no_rows(members));
        let write = store.write_chunk(env.clone(), kiseki_chunk::AUDIT_SEGMENTS);
        write.await.unwrap();
        let taken = |node: u64| {
            let local = Arc::clone(&cluster.node(node).local);
            async move { local.segments_on_devices().await[0].taken }
        };
        let at = place(&env.chunk_id, members);
        for node in &at {
            assert!(taken(*node).await > 0, "{node} of {members:?}");
        }

        let repairer = FabricRepairer::new(&cluster.peers(&SIX));
        let form = defaults_for(members.len()).strategy;
        let sources: Vec<(u64, u32)> = at.iter().copied().zip(0..).skip(1).collect();
        let lost = &cluster.node(at[0]).local;
        for (whose, counts) in [(OrgId::CLUSTER, true), (tenant(), false)] {
            lost.delete_chunk_force(&env.chunk_id).await.unwrap();
            lost.delete_fragment(&env.chunk_id, 0).await.unwrap();
            assert_eq!(taken(at[0]).await, 0);
            let done = match form {
                crate::EcStrategy::Ec { .. } => {
                    let to = (at[0], 0);
                    let repair = repairer.repair_ec(whose, env.chunk_id, &sources, to, form, LEN);
                    repair.await
                }
                crate::EcStrategy::Replication { .. } => {
                    repairer.repair(whose, env.chunk_id, at[1], at[0]).await
                }
            };
            done.unwrap();
            let used = lost.storage_stats().await.device_used_bytes;
            assert_eq!((taken(at[0]).await > 0, used > 0), (counts, true));
        }
    }
}

/// Whole copies are on the nodes that the row names, and nowhere else. A quorum
/// is one of them: the scrub, the drain and the reclaim go by the row.
#[tokio::test]
async fn a_whole_copy_is_stored_where_its_row_will_say() {
    const FIVE: [u64; 5] = [1, 2, 3, 4, 5];
    for n in 30..36 {
        let cluster = Cluster::new(5);
        let env = chunk(n);
        let row = place(&env.chunk_id, &FIVE);
        let others: Vec<u64> = FIVE.into_iter().filter(|i| !row.contains(i)).collect();
        for writer in [row[0], others[0]] {
            let store = cluster.store(writer, &FIVE, &no_rows(&FIVE));
            store.write_chunk(env.clone(), "default").await.unwrap();
            assert_eq!(store.is_held(&env.chunk_id).await, Held::Yes);
            // The last copy can arrive after the acknowledgement.
            for id in &row {
                let local = &cluster.node(*id).local;
                while !local.holds_fragment(&env.chunk_id, WHOLE_COPY).await {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
            for id in &others {
                let local = &cluster.node(*id).local;
                assert!(!local.holds_fragment(&env.chunk_id, WHOLE_COPY).await);
            }
            // The next write of the content finds that it is known here.
            let again = store.try_increment_if_exists(&env.chunk_id).await;
            assert!(again.unwrap().is_some(), "written on node {writer}");
            reads(&store, &env).await;
            for id in FIVE {
                let local = &cluster.node(id).local;
                local.delete_chunk_force(&env.chunk_id).await.unwrap();
            }
            cluster.away(&row[1..]);
            let refused = store.write_chunk(env.clone(), "default").await;
            assert!(
                matches!(refused, Err(ChunkError::QuorumLost { acks: 0 | 1, .. })),
                "{refused:?}"
            );
            assert_eq!(store.is_held(&env.chunk_id).await, Held::Unknown);
            cluster.away(&[]);
            assert_eq!(store.is_held(&env.chunk_id).await, Held::No);
            cluster
                .node(row[0])
                .local
                .delete_chunk_force(&env.chunk_id)
                .await
                .unwrap();
        }
    }
}

/// Fragments that nobody can read any more hide no older ones. `is_held` says
/// that the chunk is there, so it has to be readable.
#[tokio::test]
async fn broken_fragments_of_one_key_do_not_hide_the_other_key() {
    let env = chunk(11);
    let again = sealed_again(&env);
    let at = place(&env.chunk_id, &SIX);
    let part = |of: &Envelope, i: usize| of.ciphertext[i * LEN / 4..][..32].to_vec();

    // The second write reached three nodes. One of them has it broken, and two
    // of those that have the first one only are away.
    let cluster = Cluster::new(6);
    let store = cluster.store(at[0], &SIX, &no_rows(&SIX));
    store.write_chunk(env.clone(), "default").await.unwrap();
    cluster.away(&at[3..]);
    let refused = store.write_chunk(again.clone(), "default").await;
    refused.expect_err("three of six are too few");
    cluster.rot(at[1], &part(&again, 1));
    cluster.away(&at[3..5]);
    assert_eq!(store.is_held(&env.chunk_id).await, Held::Yes);
    reads(&store, &env).await;

    // Every node has both, and three have one of the two broken.
    for broken in [&env, &again] {
        let cluster = Cluster::new(6);
        let store = cluster.store(at[0], &SIX, &no_rows(&SIX));
        store.write_chunk(env.clone(), "default").await.unwrap();
        store.write_chunk(again.clone(), "default").await.unwrap();
        for id in &at {
            let local = &cluster.node(*id).local;
            let index = u32::try_from(at.iter().position(|a| a == id).unwrap()).unwrap();
            while local.fragment_sets(&env.chunk_id, index).await.len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        for (i, id) in at.iter().enumerate().take(3) {
            cluster.rot(*id, &part(broken, i));
        }
        assert_eq!(store.is_held(&env.chunk_id).await, Held::Yes);
        let good = if broken.auth_tag == env.auth_tag {
            &again
        } else {
            &env
        };
        reads(&store, good).await;
    }
}

/// A drain gives a slot to another node, also if the node that has it is gone
/// for good, or another one of the row is.
#[tokio::test]
async fn a_slot_moves_while_a_node_is_gone() {
    let env = chunk(12);
    let at = place(&env.chunk_id, &SIX);
    let form = defaults_for(6).strategy;
    for gone in [vec![], vec![at[0]], vec![at[3]], vec![at[0], at[3]]] {
        let cluster = Cluster::new(7);
        let all = cluster.peers(&[1, 2, 3, 4, 5, 6, 7]);
        let store = cluster.store(at[5], &SIX, &no_rows(&SIX));
        store.write_chunk(env.clone(), "default").await.unwrap();
        for (id, index) in at.iter().zip(0..) {
            let local = &cluster.node(*id).local;
            while !local.holds_fragment(&env.chunk_id, index).await {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        cluster.away(&gone);
        let sources: Vec<(u64, u32)> = at.iter().copied().zip(0..).collect();
        let repairer = FabricRepairer::new(&all);
        let moved = repairer.repair_ec(tenant(), env.chunk_id, &sources, (7, 0), form, LEN);
        moved.await.unwrap_or_else(|e| panic!("{gone:?}: {e}"));
        let mut row = at.clone();
        row[0] = 7;
        let oracle = FabricAvailabilityOracle::new(&all);
        assert!(oracle.check(env.chunk_id, &row).await[0], "{gone:?}");
    }
}
