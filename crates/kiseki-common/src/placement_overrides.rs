//! Chunks that are not where a node would compute them to be (D28k, `I-N5`,
//! `I-L5`).
//!
//! A chunk's placement is computed by rendezvous hashing over the
//! cluster's nodes. Two things make it another one: a drain moves fragments
//! off the draining node (`RelocateChunkFragment`), and the cluster had other
//! nodes when the chunk was stored. The chunk's row in the shard's
//! `cluster_chunk_state` always has the true one. The chunk read path knows
//! only the chunk id, not the tenant or shard that row lives in, so each
//! node keeps this index: the log state machine writes every placement that
//! differs into it on apply, and the chunk store reads it before computing a
//! placement.
//!
//! Every node hosts every shard (D28g stage 1), so each node's index
//! covers every row it has applied.
//!
//! A write goes by the living rows and no others. A row's place is where its
//! writer had a quorum, and nothing of a chunk is freed on any node while one
//! of its rows lives. So if rows of several shards say different places, each
//! of them is right. A dead row says nothing to a write: its bytes can be gone,
//! and so can the nodes it names.
//!
//! A read may look anywhere, because a chunk's id tells what it must find. If
//! it fails at one place it tries the next, and for a while also the places of
//! dead rows: nothing is freed before the grace period of the chunk is over,
//! and a reader can be behind the log.

use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use crate::ids::{ChunkId, OrgId, ShardId};
use crate::locks::LockOrDie;

/// Where a node computes a chunk to be.
type Computed = Box<dyn Fn(&ChunkId) -> Vec<u64> + Send + Sync>;

/// Whose row it is.
type Owner = (ShardId, OrgId);

/// The places of a chunk's living rows, and whose rows they are.
type Rows = Vec<(Owner, Vec<u64>)>;

/// How long a read still tries the place of a dead row: longer than the grace
/// period that a chunk has by default (300 s).
const READ_AFTER_DEATH: Duration = Duration::from_secs(600);

/// The last place of chunks whose rows died a short time ago.
#[derive(Default)]
struct Dead {
    places: HashMap<ChunkId, (Instant, Vec<u64>)>,
    in_order: VecDeque<(Instant, ChunkId)>,
}

impl Dead {
    fn add(&mut self, chunk: ChunkId, place: Vec<u64>, now: Instant) {
        while let Some((at, old)) = self.in_order.front().copied() {
            if now.duration_since(at) < READ_AFTER_DEATH {
                break;
            }
            self.in_order.pop_front();
            // It can have died again since.
            if self.places.get(&old).is_some_and(|(last, _)| *last == at) {
                self.places.remove(&old);
            }
        }
        self.places.insert(chunk, (now, place));
        self.in_order.push_back((now, chunk));
    }
}

/// What the owners of a chunk's rows are ordered by.
fn order((shard, tenant): &Owner) -> (uuid::Uuid, uuid::Uuid) {
    (shard.0, tenant.0)
}

/// Per-node map from chunk id to the placements in its living rows.
pub struct PlacementOverrides {
    /// In the order of the owners, so that every node goes by the same row.
    inner: RwLock<HashMap<ChunkId, Rows>>,
    /// For reads only.
    dead: RwLock<Dead>,
    computed: Computed,
}

impl std::fmt::Debug for PlacementOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlacementOverrides")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl PlacementOverrides {
    /// An index of the chunks that are elsewhere than `computed` says.
    ///
    /// `computed` must say the same for as long as the index lives, also when the cluster gets
    /// another node. What the index leaves out is where `computed` said at that time. If it said
    /// something else later, those chunks would be looked for where they are not.
    #[must_use]
    pub fn beside(computed: impl Fn(&ChunkId) -> Vec<u64> + Send + Sync + 'static) -> Self {
        Self {
            inner: RwLock::default(),
            dead: RwLock::default(),
            computed: Box::new(computed),
        }
    }

    fn differs(&self, chunk_id: &ChunkId, placement: &[u64]) -> bool {
        !placement.is_empty() && (self.computed)(chunk_id) != placement
    }

    /// The row of `owner` for this chunk lives and says `placement`, or there
    /// is no living one.
    pub fn row(&self, owner: Owner, chunk_id: ChunkId, placement: Option<&[u64]>) {
        let placement = placement.filter(|p| self.differs(&chunk_id, p));
        if placement.is_none() && self.get(&chunk_id).is_none() {
            return;
        }
        let mut chunks = self.inner.write().lock_or_die("placement_overrides.row");
        let rows = chunks.entry(chunk_id).or_default();
        let old = rows.iter().position(|(o, _)| *o == owner);
        let old = old.map(|at| rows.remove(at).1);
        if let Some(old) = old.filter(|old| placement != Some(old)) {
            let mut dead = self.dead.write().lock_or_die("placement_overrides.row");
            dead.add(chunk_id, old, Instant::now());
        }
        if let Some(placement) = placement {
            let at = rows.partition_point(|(o, _)| order(o) < order(&owner));
            rows.insert(at, (owner, placement.to_vec()));
        }
        if rows.is_empty() {
            chunks.remove(&chunk_id);
        }
    }

    /// These are all the living rows of `shard`.
    pub fn shard<'a>(
        &self,
        shard: ShardId,
        living: impl Iterator<Item = (OrgId, ChunkId, &'a [u64])>,
    ) {
        let living = living.filter(|(_, chunk, p)| self.differs(chunk, p));
        let living: Vec<_> = living.map(|(t, c, p)| (t, c, p.to_vec())).collect();
        let mut chunks = self.inner.write().lock_or_die("placement_overrides.shard");
        let mut old = Vec::new();
        chunks.retain(|chunk, rows| {
            rows.retain(|((s, _), place)| {
                if *s == shard {
                    old.push((*chunk, place.clone()));
                }
                *s != shard
            });
            !rows.is_empty()
        });
        for (tenant, chunk, placement) in living {
            let rows = chunks.entry(chunk).or_default();
            let at = rows.partition_point(|(o, _)| order(o) < order(&(shard, tenant)));
            rows.insert(at, ((shard, tenant), placement));
        }
        let lives = |(chunk, place): &(ChunkId, Vec<u64>)| {
            let rows = chunks.get(chunk);
            rows.is_some_and(|rows| rows.iter().any(|(_, p)| p == place))
        };
        old.retain(|row| !lives(row));
        let mut dead = self.dead.write().lock_or_die("placement_overrides.shard");
        for (chunk, place) in old {
            dead.add(chunk, place, Instant::now());
        }
    }

    /// Where the chunk is by a living row, if that is not the computed place.
    #[must_use]
    pub fn get(&self, chunk_id: &ChunkId) -> Option<Vec<u64>> {
        let chunks = self.inner.read().lock_or_die("placement_overrides.get");
        let (_, placement) = chunks.get(chunk_id)?.first()?;
        Some(placement.clone())
    }

    /// Where a chunk is whose living row is not in the index.
    #[must_use]
    pub fn computed(&self, chunk_id: &ChunkId) -> Vec<u64> {
        (self.computed)(chunk_id)
    }

    /// Where a read looks for the chunk, one place after the other. An empty
    /// one stands for the computed place.
    #[must_use]
    pub fn to_read(&self, chunk_id: &ChunkId) -> Vec<Vec<u64>> {
        let chunks = self.inner.read().lock_or_die("placement_overrides.read");
        let living = chunks.get(chunk_id).into_iter().flatten();
        let mut places: Vec<Vec<u64>> = living.map(|(_, place)| place.clone()).collect();
        drop(chunks);
        places.push(Vec::new());
        let dead = self.dead.read().lock_or_die("placement_overrides.read");
        places.extend(dead.places.get(chunk_id).map(|(_, place)| place.clone()));
        places
    }

    /// Number of chunks that this node knows to be elsewhere.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .lock_or_die("placement_overrides.len")
            .len()
    }

    /// Whether every chunk is where it is computed to be.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHUNK: ChunkId = ChunkId([1; 32]);

    fn owner(shard: u128) -> Owner {
        (
            ShardId(uuid::Uuid::from_u128(shard)),
            OrgId(uuid::Uuid::from_u128(9)),
        )
    }

    fn index() -> PlacementOverrides {
        PlacementOverrides::beside(|_| vec![4, 5, 6])
    }

    #[test]
    fn only_a_chunk_that_is_elsewhere_is_kept() {
        let o = index();
        o.row(owner(1), CHUNK, Some(&[4, 5, 6]));
        o.row(owner(1), CHUNK, Some(&[]));
        assert!(o.is_empty());
        o.row(owner(1), CHUNK, Some(&[1, 2, 3]));
        assert_eq!(o.get(&CHUNK), Some(vec![1, 2, 3]));
        assert_eq!(o.get(&ChunkId([2; 32])), None);
        o.row(owner(1), CHUNK, Some(&[1, 2, 7]));
        assert_eq!(o.get(&CHUNK), Some(vec![1, 2, 7]), "it was moved");
        o.row(owner(1), CHUNK, Some(&[4, 5, 6]));
        assert!(o.is_empty(), "it is where a node computes it to be");
    }

    /// I-L5: where a dead row says, the bytes can be gone.
    #[test]
    fn a_dead_row_says_nothing_and_a_living_one_goes_on() {
        let o = index();
        o.row(owner(1), CHUNK, Some(&[1, 2, 3]));
        o.row(owner(2), CHUNK, Some(&[3, 2, 1]));
        assert_eq!(o.get(&CHUNK), Some(vec![1, 2, 3]));
        o.row(owner(1), CHUNK, None);
        assert_eq!(o.get(&CHUNK), Some(vec![3, 2, 1]));
        o.row(owner(2), CHUNK, None);
        assert_eq!((o.get(&CHUNK), o.len()), (None, 0));
    }

    /// A read tries the living rows, the computed place, and the place of the
    /// row that died last.
    #[test]
    fn a_read_tries_a_dead_row_last() {
        let o = index();
        let computed = Vec::new();
        assert_eq!(o.to_read(&CHUNK), vec![computed.clone()]);
        o.row(owner(1), CHUNK, Some(&[1, 2, 3]));
        o.row(owner(1), CHUNK, Some(&[1, 2, 3]));
        o.row(owner(2), CHUNK, Some(&[3, 2, 1]));
        let living = [vec![1, 2, 3], vec![3, 2, 1], computed.clone()];
        assert_eq!(o.to_read(&CHUNK), living);
        o.row(owner(1), CHUNK, None);
        let one_died = [vec![3, 2, 1], computed.clone(), vec![1, 2, 3]];
        assert_eq!(o.to_read(&CHUNK), one_died);
        // A snapshot in which one row goes on and the other is gone.
        let (other, (shard, tenant)) = (ChunkId([2; 32]), owner(2));
        o.row(owner(2), other, Some(&[7, 8, 9]));
        o.shard(shard, [(tenant, other, &[7, 8, 9][..])].into_iter());
        let all_died = [computed.clone(), vec![3, 2, 1]];
        assert_eq!((o.get(&CHUNK), o.to_read(&CHUNK)), (None, all_died.into()));
        assert_eq!(o.to_read(&other), [vec![7, 8, 9], computed]);
    }

    #[test]
    fn a_dead_place_is_forgotten_in_the_end() {
        let (mut dead, start) = (Dead::default(), Instant::now());
        let later = |s| start + Duration::from_secs(s);
        let (a, b, c) = (ChunkId([1; 32]), ChunkId([2; 32]), ChunkId([3; 32]));
        dead.add(a, vec![1], start);
        dead.add(b, vec![2], start);
        dead.add(a, vec![3], later(599));
        assert_eq!(dead.places.len(), 2);
        dead.add(c, vec![4], later(600));
        assert_eq!(dead.places.get(&b), None);
        assert_eq!(dead.places[&a].1, [3], "it died again");
        dead.add(c, vec![4], later(1199));
        assert_eq!((dead.places.len(), dead.in_order.len()), (1, 2));
    }

    /// After a snapshot a shard's rows are those of the snapshot.
    #[test]
    fn the_rows_of_a_shard_replace_those_it_had() {
        let o = index();
        o.row(owner(1), CHUNK, Some(&[1, 2, 3]));
        o.row(owner(2), ChunkId([2; 32]), Some(&[1, 2, 3]));
        let (shard, tenant) = owner(1);
        let new: [u64; 3] = [7, 8, 9];
        o.shard(shard, [(tenant, ChunkId([3; 32]), &new[..])].into_iter());
        assert_eq!(o.get(&CHUNK), None);
        assert_eq!(o.get(&ChunkId([2; 32])), Some(vec![1, 2, 3]), "another's");
        assert_eq!(o.get(&ChunkId([3; 32])), Some(vec![7, 8, 9]));
        o.shard(shard, [(tenant, CHUNK, &[4, 5, 6][..])].into_iter());
        assert_eq!(o.len(), 1);
    }
}
