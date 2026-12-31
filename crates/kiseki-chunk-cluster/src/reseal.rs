//! A chunk is sealed again under a later system key, and what is under the older ones goes
//! (ADR-003 Rev 3, "Retiring an epoch", steps 2 to 4).
//!
//! The leader of a shard does this for the chunks that its rows name. Whoever does it gets the same
//! bytes, so two may do it at once, and one that stops in the middle leaves nothing to clean up:
//! the chunk comes round again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::join_all;
use kiseki_chunk::{pool_of, AsyncChunkOps, ChunkError, FragmentSet, StoredSet, WHOLE_COPY};
use kiseki_common::ids::{ChunkId, ChunkRef, CompositionId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_crypto::chunk_id::digest_of;
use kiseki_crypto::envelope::Envelope;
use kiseki_log::error::LogError;

use crate::peer::{ResealStep, Resealed};
use crate::reclaim::{all_decided, Moment};
use crate::scrub::ChunkPlacementWithLen;
use crate::{without_bytes, ClusteredChunkStore, Holder, LiveRows, ScrubScheduler};

/// All nodes are asked again whether they have the key after so long.
const AGREED_FOR: Duration = Duration::from_secs(60);

const NOT_WANTED: &str =
    "the request was taken back, or is another one now, or the cluster is in maintenance";

/// A holder writes a part, syncs it and reads it back in this time. One that takes longer goes on,
/// and says yes at once when it is asked again.
const KEEP_LIMIT: Duration = Duration::from_secs(10);

/// Why nothing can seal a chunk again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CannotSeal {
    /// Its tenant was crypto-shredded, so nobody can ever open it.
    Shredded,
    /// It may be possible later.
    Now(String),
}

impl std::fmt::Display for CannotSeal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shredded => write!(f, "its tenant was crypto-shredded"),
            Self::Now(why) => write!(f, "{why}"),
        }
    }
}

/// What the node that seals again knows besides the chunks.
#[async_trait]
pub trait Sealing: Send + Sync {
    /// The epoch that this node seals under. `None`: it has no key.
    fn seals_under(&self) -> Option<u64>;

    /// All nodes that the control plane has not evicted, this one included.
    ///
    /// # Errors
    /// This node does not know them.
    async fn nodes(&self) -> Result<Vec<u64>, String>;

    /// Whether the tenant's key can be had, so that `named` can be opened.
    ///
    /// # Errors
    /// It cannot, and why.
    async fn can_open(&self, tenant: OrgId, named: &ChunkRef) -> Result<(), CannotSeal>;

    /// Whether the tenant was crypto-shredded. `false` also if that cannot be told now.
    async fn is_shredded(&self, tenant: OrgId) -> bool;

    /// `old` opened with the secret that `named` has for `tenant`, and sealed under `epoch`.
    ///
    /// # Errors
    /// The tenant's key cannot be had, or `old` is not what `named` names.
    async fn seal_again(
        &self,
        tenant: OrgId,
        named: &ChunkRef,
        old: &Envelope,
        epoch: u64,
    ) -> Result<Envelope, CannotSeal>;
}

/// Which part of a chunk, on which node.
type Slot = (u32, u64);

/// What came of a chunk.
#[derive(Debug, PartialEq, Eq)]
pub enum Kept {
    /// No row says that it is in the chunk stores: it is small, or it was deleted meanwhile.
    NotStored,
    /// Nothing of it is under an old key.
    Already,
    /// It was sealed again, and nothing under the old key is left.
    Replaced,
    /// Each slot has it under the new key on its disk, and what is older can go later.
    Beside(Waiting),
    /// It stays, and stands in nobody's way: its tenant was crypto-shredded.
    OfShredded,
}

/// Why a chunk stays as it is for now.
#[derive(Debug, PartialEq, Eq)]
pub enum NotKept {
    /// No chunk can be sealed again now.
    Any(String),
    /// This one cannot.
    This(String),
}

/// A chunk that has more parts than it needs.
#[derive(Debug, PartialEq, Eq)]
pub struct Waiting {
    /// Which said that they have it durably.
    slots: Vec<Slot>,
    /// What they have.
    set: FragmentSet,
    /// How much more is on all disks together.
    bytes: u64,
}

/// Chunks whose older parts go together.
#[derive(Debug, Default)]
pub struct Batch {
    waiting: HashMap<ChunkId, Waiting>,
    bytes: u64,
    /// When the last holder said yes.
    last_yes: Option<Moment>,
    /// That moment is also late enough for writers whose clocks are ahead.
    clocks_known: bool,
}

impl Batch {
    /// See [`Waiting`].
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// How many chunks these are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.waiting.len()
    }

    /// There is nothing to do.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Whether the chunk is one of these.
    #[must_use]
    pub fn contains(&self, chunk_id: &ChunkId) -> bool {
        self.waiting.contains_key(chunk_id)
    }
}

/// What came of a [`Batch`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Finished {
    /// Of so many chunks nothing is left under an old key.
    pub done: usize,
    /// So many come round again.
    pub again: usize,
}

/// Where the chunks are, as the rows of all shards said a moment ago.
pub struct Rows(Option<LiveRows>);

/// Some of the chunks that objects name.
#[derive(Debug, Default)]
pub struct Page {
    /// Whose object names what.
    pub named: Vec<(OrgId, ChunkRef)>,
    /// So many others are in slabs.
    pub in_slabs: u64,
    /// The last object looked at. `None`: there are no more.
    pub last: Option<CompositionId>,
}

/// The objects of the shards that this node leads.
#[async_trait]
pub trait Objects: Send + Sync {
    /// Those behind `after`, as they are now.
    ///
    /// # Errors
    /// The store cannot be read.
    async fn page(&self, after: Option<CompositionId>) -> Result<Page, String>;
}

/// What a round came to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Round {
    /// So many chunks were sealed again, and nothing of them is left under an old key.
    pub done: u64,
    /// So many stay, of those up to `at`.
    pub left: u64,
    /// So many stay for good: nothing can seal a slab again.
    pub in_slabs: u64,
    /// So many were of tenants that are crypto-shredded. They are not among those that stay.
    pub of_shredded: u64,
    /// Why one of those that stay does.
    pub why: Option<String>,
    /// Why it did not look at all objects.
    pub ended: Option<String>,
    /// The last object that the round is through with. The next one goes on behind it.
    pub at: Option<CompositionId>,
}

/// How much one round does before it stops to drop what is older.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// So many chunks at most have more parts than they need.
    pub chunks: usize,
    /// This part of what is free on this node's devices.
    pub of_free: u64,
    /// The rows are read again after this.
    pub rows_for: Duration,
    /// The shards have this long to decide on older writes.
    pub decide: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            chunks: 1 << 20,
            of_free: 20,
            rows_for: Duration::from_secs(600),
            decide: Duration::from_secs(3600),
        }
    }
}

/// So many chunks are sealed again at once.
const AT_ONCE: usize = 4;

/// One per node.
pub struct Resealer {
    store: Arc<ClusteredChunkStore>,
    /// It knows the rows of all shards.
    scrub: Arc<ScrubScheduler>,
    sealing: Arc<dyn Sealing>,
    /// The grace period of the chunk stores.
    grace: Duration,
    /// Under which epoch all nodes seal, and when they said so.
    agreed: tokio::sync::Mutex<Option<(u64, Instant)>>,
    /// These have no room for a second part.
    full: Mutex<BTreeSet<u64>>,
    /// These did not keep a part not long ago. If the others were asked at the same time,
    /// each would have the chunk twice, and nothing of it could go.
    failing: Mutex<BTreeMap<u64, Failing>>,
    /// See [`FAILS`].
    pub(crate) rest: Duration,
}

/// A node that failed for so many chunks in a row is asked again only after [`Resealer::rest`]. For
/// fewer it can be the chunk.
const FAILS: usize = 3;

/// So many yeses in a row, and it is one like the others again. One that fails now and then would
/// have the others store a good part of the chunks twice otherwise.
const MAKE_GOOD: usize = 32;

struct Failing {
    in_a_row: usize,
    yeses: usize,
    at: Instant,
    why: String,
}

/// What a node does when it is asked for `step`. `epoch`: the one that it seals under.
pub(crate) async fn done_here(
    local: &dyn AsyncChunkOps,
    epoch: Option<u64>,
    step: ResealStep,
) -> Result<Resealed, ChunkError> {
    let mut answer = Resealed::default();
    answer.done = match step {
        ResealStep::SealsUnder => {
            answer.epoch = epoch.unwrap_or(0);
            local.storage_stats().await.has_room_for_a_second_part()
        }
        ResealStep::Keep {
            index,
            pool,
            part,
            digest,
        } => {
            local.keep_durably(index, part, &pool, digest).await?;
            true
        }
        ResealStep::DropOlder {
            chunk_id,
            index,
            kept,
            up_to,
        } => local.drop_older(&chunk_id, index, kept, up_to).await?,
    };
    Ok(answer)
}

fn is_old(set: &StoredSet, up_to: u64) -> bool {
    set.epoch <= up_to
}

impl Resealer {
    /// `store` and `scrub` are those of this node.
    #[must_use]
    pub fn new(
        store: Arc<ClusteredChunkStore>,
        scrub: Arc<ScrubScheduler>,
        sealing: Arc<dyn Sealing>,
        grace: Duration,
    ) -> Self {
        Self {
            store,
            scrub,
            sealing,
            grace,
            agreed: tokio::sync::Mutex::new(None),
            full: Mutex::default(),
            failing: Mutex::default(),
            rest: AGREED_FOR,
        }
    }

    /// A server without others has each chunk itself, and may count no references.
    fn is_alone(&self) -> bool {
        self.store.peers.is_empty() && self.store.cfg.cluster_nodes.is_empty()
    }

    /// For [`Self::keep`].
    ///
    /// # Errors
    /// This node cannot say what the rows of all shards are now.
    pub async fn rows(&self) -> Result<Rows, LogError> {
        if self.is_alone() {
            return Ok(Rows(None));
        }
        self.scrub.live_rows().await.map(|rows| Rows(Some(rows)))
    }

    fn holder(&self, node: u64) -> Holder<'_> {
        if self.is_alone() {
            Holder::Here
        } else {
            self.store.holder(node)
        }
    }

    async fn sets_at(&self, id: &ChunkId, (index, node): Slot) -> Result<Vec<StoredSet>, String> {
        match self.holder(node) {
            Holder::Unknown => Err(format!("node {node} is not known here")),
            Holder::Here => Ok(self.store.local.fragment_sets(id, index).await),
            Holder::Peer(peer) => {
                let sets = peer.fragment_sets(*id, index);
                let sets = tokio::time::timeout(self.store.cfg.get_timeout, sets).await;
                let sets = sets.map_err(|_| format!("node {node} does not answer"))?;
                sets.map_err(|e| format!("node {node}: {e}"))
            }
        }
    }

    /// Whether the node has done it.
    async fn step(&self, node: u64, step: ResealStep) -> Result<Resealed, String> {
        let answer = async {
            match self.holder(node) {
                Holder::Unknown => Err("it is not known here".to_owned()),
                Holder::Here => {
                    let epoch = self.sealing.seals_under();
                    let done = done_here(self.store.local.as_ref(), epoch, step).await;
                    done.map_err(|e| e.to_string())
                }
                Holder::Peer(peer) => peer.reseal(step).await.map_err(|e| e.to_string()),
            }
        };
        let answer = tokio::time::timeout(KEEP_LIMIT, answer).await;
        answer.unwrap_or_else(|_| Err("it does not answer".into()))
    }

    /// The one epoch, later than `up_to`, that all nodes seal under.
    ///
    /// # Errors
    /// One does not, or it is not known.
    pub async fn agreed(&self, up_to: u64) -> Result<u64, String> {
        self.all_seal_under(up_to).await.map_err(|why| match why {
            NotKept::Any(why) | NotKept::This(why) => why,
        })
    }

    /// Step 2: the epoch that this node seals under, if all others do so too. Otherwise one of them
    /// could not read a chunk any more that was sealed again.
    async fn all_seal_under(&self, up_to: u64) -> Result<u64, NotKept> {
        let not = |why: String| Err(NotKept::Any(why));
        let Some(epoch) = self.sealing.seals_under().filter(|epoch| *epoch > up_to) else {
            return not(format!("this node has no key later than epoch {up_to}"));
        };
        // Whoever comes meanwhile waits for the answer.
        let mut agreed = self.agreed.lock().await;
        if agreed.is_some_and(|(then, at)| then == epoch && at.elapsed() < AGREED_FOR) {
            return Ok(epoch);
        }
        *agreed = None;
        let now = Instant::now();
        let nodes = self.sealing.nodes().await.map_err(NotKept::Any)?;
        let asked = nodes.iter().map(|node| async move {
            let answer = self.step(*node, ResealStep::SealsUnder).await;
            (node, answer)
        });
        let mut full = BTreeSet::new();
        for (node, answer) in join_all(asked).await {
            match answer {
                Ok(its) if its.epoch == epoch => {
                    if !its.done {
                        full.insert(*node);
                    }
                }
                Ok(its) => {
                    let its = its.epoch;
                    let why = format!("node {node} seals under epoch {its}, and this one {epoch}");
                    return not(why);
                }
                Err(why) => return not(format!("node {node}: {why}")),
            }
        }
        *self.full.lock().lock_or_die("reseal.full") = full;
        *agreed = Some((epoch, now));
        Ok(epoch)
    }

    fn failing(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Failing>> {
        self.failing.lock().lock_or_die("reseal.failing")
    }

    /// Whether a node is asked before the others, who wait for its yes. `lacks`: it needs room.
    ///
    /// # Errors
    /// It is not asked now, and so nobody is.
    fn is_asked_first(&self, node: u64, lacks: bool) -> Result<bool, String> {
        if lacks && self.full.lock().lock_or_die("reseal.full").contains(&node) {
            return Err(format!("node {node} takes no parts, it is nearly full"));
        }
        match self.failing().get(&node) {
            Some(its) if its.in_a_row >= FAILS && its.at.elapsed() < self.rest => {
                Err(its.why.clone())
            }
            its => Ok(its.is_some()),
        }
    }

    /// Each holder keeps its part.
    ///
    /// # Errors
    /// One did not, and why.
    async fn ask(
        &self,
        slots: &[Slot],
        parts: &mut BTreeMap<Slot, Vec<u8>>,
        new: &Envelope,
        pool: &str,
    ) -> Result<(), String> {
        let sent = slots.iter().filter_map(|slot| {
            let part = parts.remove(slot)?;
            let step = ResealStep::Keep {
                index: slot.0,
                pool: pool.to_owned(),
                digest: digest_of(&part),
                part: Envelope {
                    ciphertext: part,
                    ..without_bytes(new)
                },
            };
            Some(async move { (slot.1, self.step(slot.1, step).await) })
        });
        let mut all = Ok(());
        for (node, answer) in join_all(sent).await {
            let Err(failed) = answer else {
                let mut failing = self.failing();
                if let Some(its) = failing.get_mut(&node) {
                    (its.in_a_row, its.yeses) = (0, its.yeses + 1);
                    if its.yeses >= MAKE_GOOD {
                        failing.remove(&node);
                    }
                }
                continue;
            };
            let why = format!("node {node}: {failed}");
            let mut failing = self.failing();
            let before = failing.get(&node).map_or(0, |its| its.in_a_row);
            let its = Failing {
                in_a_row: before + 1,
                yeses: 0,
                at: Instant::now(),
                why: why.clone(),
            };
            failing.insert(node, its);
            all = Err(why);
        }
        all
    }

    /// Steps 2 and 3 for one chunk: each slot of each of its rows has it durably under a key
    /// later than `up_to`.
    ///
    /// # Errors
    /// It stays as it is for now, though some slots may have more than before.
    pub async fn keep(
        &self,
        rows: &Rows,
        tenant: OrgId,
        named: &ChunkRef,
        up_to: u64,
    ) -> Result<Kept, NotKept> {
        let id = named.chunk_id;
        let mut of_chunk = rows.0.as_ref().and_then(|rows| rows.places(&id));
        let now;
        if of_chunk.is_none() && !self.is_alone() {
            // It is small, or its row came after `rows`.
            now = self.scrub.places_now(tenant, id).await;
            of_chunk = match &now {
                Ok(None) => return Ok(Kept::NotStored),
                Ok(Some(now)) => Some(now),
                Err(e) => return Err(NotKept::This(e.to_string())),
            };
        }
        if of_chunk.is_some_and(<[_]>::is_empty) {
            return Err(NotKept::This("its rows do not say where it is".into()));
        }
        let of_chunk = of_chunk.unwrap_or_default();
        let slots = if self.is_alone() {
            let here = self.store.local.fragment_sets(&id, WHOLE_COPY).await;
            here.first().map(|_| (WHOLE_COPY, 0)).into_iter().collect()
        } else {
            self.slots(of_chunk)
        };
        if slots.is_empty() {
            return Ok(Kept::NotStored);
        }
        let held = join_all(slots.iter().map(|slot| self.sets_at(&id, *slot))).await;
        let held: Result<Vec<_>, _> = held.into_iter().collect();
        let held = held.map_err(NotKept::This)?;
        let has_old = |sets: &[StoredSet]| sets.iter().any(|set| is_old(set, up_to));
        if !held.iter().any(|sets| has_old(sets)) {
            // A part that is missing is for the repair, which finds no old one either.
            return Ok(Kept::Already);
        }

        let epoch = self.all_seal_under(up_to).await?;
        let (mut first, mut then) = (Vec::new(), Vec::new());
        for (slot, sets) in slots.iter().zip(&held) {
            // A whole copy is replaced. One that is new, or not there, has nothing to replace.
            if slot.0 == WHOLE_COPY && !has_old(sets) {
                continue;
            }
            let lacks = !sets.iter().any(|set| set.epoch == epoch);
            let is_first = self.is_asked_first(slot.1, lacks);
            let group = if is_first.map_err(NotKept::This)? {
                &mut first
            } else {
                &mut then
            };
            group.push(*slot);
        }
        // Before all of it is read for nothing.
        match self.sealing.can_open(tenant, named).await {
            Ok(()) => {}
            Err(CannotSeal::Shredded) => return Ok(Kept::OfShredded),
            Err(CannotSeal::Now(why)) => return Err(NotKept::This(why)),
        }
        let old = self.read(&id, of_chunk).await.map_err(NotKept::This)?;
        let new = self.sealing.seal_again(tenant, named, &old, epoch).await;
        let new = new.map_err(|why| NotKept::This(why.to_string()))?;
        if new.system_epoch.0 != epoch || new.chunk_id != id {
            return Err(NotKept::This("it was sealed as something else".into()));
        }
        let parts = self.parts(&new, of_chunk, &slots);
        let mut parts = parts.map_err(NotKept::This)?;
        drop(old);
        let extra = parts.iter().filter(|((index, _), _)| *index != WHOLE_COPY);
        let bytes = extra.map(|(_, part)| part.len() as u64).sum();
        let pool = pool_of(tenant, "default");
        for group in [first, then] {
            let kept = self.ask(&group, &mut parts, &new, pool).await;
            kept.map_err(NotKept::This)?;
        }
        if slots.iter().all(|(index, _)| *index == WHOLE_COPY) {
            return Ok(Kept::Replaced);
        }
        Ok(Kept::Beside(Waiting {
            slots,
            set: new.auth_tag,
            bytes,
        }))
    }

    /// All that the rows say has a part.
    fn slots(&self, rows: &[ChunkPlacementWithLen]) -> Vec<Slot> {
        let mut slots = std::collections::BTreeSet::new();
        for row in rows {
            let stored = self.store.stored_at(&row.chunk_id, &row.placement);
            let whole = matches!(stored.strategy, crate::ec::EcStrategy::Replication { .. });
            let of_row = (0..).zip(row.placement.iter().copied());
            slots.extend(of_row.map(|(i, node)| (if whole { WHOLE_COPY } else { i }, node)));
        }
        slots.into_iter().collect()
    }

    /// The chunk as a reader gets it, from where one of its rows says.
    async fn read(&self, id: &ChunkId, rows: &[ChunkPlacementWithLen]) -> Result<Envelope, String> {
        if self.is_alone() {
            let read = self.store.local.read_chunk(id, None).await;
            return read.map_err(|e| e.to_string());
        }
        let mut failed = String::from("no row says where it is");
        for row in rows {
            let stored = self.store.stored_at(id, &row.placement);
            let len = u64::try_from(row.original_len).ok();
            match self.store.read_stored(id, stored, len).await {
                Ok(read) => return Ok(read),
                Err(e) => failed = e.to_string(),
            }
        }
        Err(failed)
    }

    /// What each slot gets. A mistake in here would be copied to all of them, so fragments are put
    /// together again first, as a reader does: the first ones and the last ones.
    fn parts(
        &self,
        new: &Envelope,
        rows: &[ChunkPlacementWithLen],
        slots: &[Slot],
    ) -> Result<BTreeMap<Slot, Vec<u8>>, String> {
        let mut parts = BTreeMap::new();
        for (index, node) in slots {
            if *index == WHOLE_COPY {
                parts.insert((*index, *node), new.ciphertext.clone());
            }
        }
        for row in rows {
            let strategy = self.store.stored_at(&new.chunk_id, &row.placement).strategy;
            let crate::ec::EcStrategy::Ec { .. } = strategy else {
                continue;
            };
            let routes = crate::ec::encode_for_placement(strategy, &new.ciphertext, &row.placement);
            let routes = routes.map_err(|e| e.to_string())?;
            let need = strategy.min_fragments_for_read();
            for some in [&routes[..need], &routes[routes.len() - need..]] {
                let some: Vec<_> = some
                    .iter()
                    .map(|route| crate::ec::FragmentResponse {
                        fragment_index: route.fragment_index,
                        bytes: route.bytes.clone(),
                    })
                    .collect();
                let len = new.ciphertext.len();
                let whole = crate::ec::decode_from_responses(strategy, &some, len);
                if whole.map_err(|e| e.to_string())? != new.ciphertext {
                    return Err("its fragments do not make the chunk".into());
                }
            }
            for route in routes {
                let slot = (route.fragment_index, route.peer_id);
                let before = parts.insert(slot, route.bytes);
                if before.is_some_and(|before| before != parts[&slot]) {
                    return Err("two of its rows want other fragments on the same node".into());
                }
            }
        }
        Ok(parts)
    }

    /// The older parts of the chunk go with those of `batch`.
    pub fn add(&self, batch: &mut Batch, chunk_id: ChunkId, waiting: Waiting) {
        batch.bytes += waiting.bytes;
        batch.waiting.insert(chunk_id, waiting);
        batch.last_yes = Some(Moment::now(self.scrub.log()));
        batch.clocks_known = false;
    }

    /// Step 4: the parts of the epochs up to `up_to` go. `None`: a write from before the last holder
    /// said yes can still name a slot that nobody has asked. Ask again later.
    ///
    /// # Errors
    /// This node cannot say what the rows of all shards are now.
    pub async fn drop_older(
        &self,
        batch: &mut Batch,
        up_to: u64,
    ) -> Result<Option<Finished>, LogError> {
        let Some(last_yes) = &mut batch.last_yes else {
            return Ok(Some(Finished::default()));
        };
        if last_yes.at.elapsed() < self.grace {
            return Ok(None);
        }
        let shards = self.scrub.shards_caught_up().await?;
        if !std::mem::replace(&mut batch.clocks_known, true) {
            // This node may have heard only now how far the clocks of the writers are.
            last_yes.wall_ms = last_yes.wall_ms.max(self.scrub.log().settled_ms());
        }
        if !all_decided(self.scrub.log(), &shards, *last_yes).await? {
            return Ok(None);
        }
        let rows = self.scrub.live_rows().await?;
        let mut finished = Finished::default();
        for (chunk_id, waiting) in std::mem::take(batch).waiting {
            let now = self.slots(rows.places(&chunk_id).unwrap_or_default());
            let asked = now.iter().all(|slot| waiting.slots.contains(slot));
            let went = asked && self.drop_one(chunk_id, &waiting, up_to).await;
            // Of a chunk that was deleted meanwhile nothing comes round.
            if went || now.is_empty() {
                finished.done += 1;
            } else {
                finished.again += 1;
            }
        }
        Ok(Some(finished))
    }

    async fn drop_one(&self, chunk_id: ChunkId, waiting: &Waiting, up_to: u64) -> bool {
        let fragments = waiting.slots.iter().filter(|(i, _)| *i != WHOLE_COPY);
        let asked = fragments.map(|(index, node)| {
            let step = ResealStep::DropOlder {
                chunk_id,
                index: *index,
                kept: waiting.set,
                up_to,
            };
            self.step(*node, step)
        });
        let mut all = true;
        for answer in join_all(asked).await {
            match answer {
                Ok(answer) => all &= answer.done,
                Err(why) => {
                    tracing::debug!(%chunk_id, %why, "a part under an old key stays for now");
                    all = false;
                }
            }
        }
        all
    }
}

impl Resealer {
    /// Steps 2 to 4 for all chunks that `objects` name behind `after`. It ends early when `wanted`
    /// says no.
    pub async fn round(
        &self,
        objects: &dyn Objects,
        after: Option<CompositionId>,
        up_to: u64,
        pace: Pace,
        wanted: &(dyn Fn() -> bool + Send + Sync),
    ) -> Round {
        let mut round = Round {
            at: after,
            ..Round::default()
        };
        let mut batch = Batch::default();
        *self.agreed.lock().await = None;
        let ended = self.look_at_all(objects, up_to, pace, wanted, &mut batch, &mut round);
        round.ended = match ended.await {
            Ok(()) => None,
            // What is there twice does not stay so for that, unless nobody wants it any more.
            Err(why) => match self
                .finish(&mut batch, up_to, pace, wanted, &mut round)
                .await
            {
                Ok(()) => Some(why),
                Err(also) => Some(format!("{why}; {also}")),
            },
        };
        round
    }

    // A page is what is looked at, the pace how fast.
    #[allow(clippy::similar_names)]
    async fn look_at_all(
        &self,
        objects: &dyn Objects,
        up_to: u64,
        pace: Pace,
        wanted: &(dyn Fn() -> bool + Send + Sync),
        batch: &mut Batch,
        round: &mut Round,
    ) -> Result<(), String> {
        let text = |e: LogError| e.to_string();
        let mut rows = self.rows().await.map_err(text)?;
        let mut read_at = Instant::now();
        let mut most = self.room(pace).await;
        loop {
            let page = objects.page(round.at).await?;
            // The next round looks at this page again if this one ends here.
            let (mut stay, mut shredded) = (0, 0);
            for some in page.named.chunks(AT_ONCE) {
                if !wanted() {
                    return Err(NOT_WANTED.into());
                }
                let mut asked = HashSet::new();
                let mut is_new = |id: &ChunkId| !batch.contains(id) && asked.insert(*id);
                let some = some.iter().filter(|(_, c)| is_new(&c.chunk_id));
                let some: Vec<_> = some.collect();
                let kept = some.into_iter().map(|(tenant, named)| {
                    let kept = self.keep(&rows, *tenant, named, up_to);
                    async move { (named.chunk_id, kept.await) }
                });
                let mut stop = None;
                for (chunk_id, kept) in join_all(kept).await {
                    match kept {
                        Ok(Kept::NotStored | Kept::Already) => {}
                        Ok(Kept::Replaced) => round.done += 1,
                        Ok(Kept::OfShredded) => shredded += 1,
                        Ok(Kept::Beside(waiting)) => self.add(batch, chunk_id, waiting),
                        Err(NotKept::This(why)) => {
                            tracing::debug!(%chunk_id, why, "a chunk stays under its old key for now");
                            stay += 1;
                            round.why = Some(why);
                        }
                        Err(NotKept::Any(why)) => stop = Some(why),
                    }
                }
                if let Some(why) = stop {
                    return Err(why);
                }
                let full = batch.len() >= pace.chunks || batch.bytes() >= most;
                if full {
                    self.finish(batch, up_to, pace, wanted, round).await?;
                }
                if full || read_at.elapsed() >= pace.rows_for {
                    rows = self.rows().await.map_err(text)?;
                    read_at = Instant::now();
                    most = self.room(pace).await;
                }
            }
            if page.last.is_none() {
                self.finish(batch, up_to, pace, wanted, round).await?;
            }
            round.left += stay;
            round.of_shredded += shredded;
            round.in_slabs += page.in_slabs;
            if page.last.is_none() {
                return Ok(());
            }
            round.at = page.last;
        }
    }

    /// So many bytes may be on the disks twice.
    async fn room(&self, pace: Pace) -> u64 {
        let of = self.store.local.storage_stats().await;
        of.device_total_bytes.saturating_sub(of.device_used_bytes) / pace.of_free.max(1)
    }

    /// Step 4 for `batch`, as soon as it may be. If that does not come, its chunks come round again.
    async fn finish(
        &self,
        batch: &mut Batch,
        up_to: u64,
        pace: Pace,
        wanted: &(dyn Fn() -> bool + Send + Sync),
        round: &mut Round,
    ) -> Result<(), String> {
        let again = self
            .grace
            .clamp(Duration::from_millis(20), Duration::from_secs(5));
        let began = Instant::now();
        while !batch.is_empty() {
            let why = if wanted() {
                match self.drop_older(batch, up_to).await {
                    Ok(Some(finished)) => {
                        round.done += finished.done as u64;
                        if finished.again > 0 {
                            round.left += finished.again as u64;
                            let why =
                                "a holder has not dropped its old part, or has the new one no more";
                            round.why = Some(why.into());
                        }
                        return Ok(());
                    }
                    Ok(None) => "a shard can still take a write from before".to_owned(),
                    Err(e) => e.to_string(),
                }
            } else {
                NOT_WANTED.to_owned()
            };
            if !wanted() || began.elapsed() >= self.grace + pace.decide {
                round.left += std::mem::take(batch).len() as u64;
                return Err(why);
            }
            tokio::time::sleep(again).await;
        }
        Ok(())
    }
}
