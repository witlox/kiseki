//! #342 drain execution (ADR-035 §3, `I-N2`, `I-N3`).
//!
//! The control plane replicates which nodes are draining
//! (`ControlCommand::SetNodeDraining`, ADR-035 §2). Every node runs this
//! driver. For each shard it leads, it takes at most one membership step per
//! tick, chosen by [`plan`]:
//!
//! "Healthy" below means "not draining", counted by membership: a voter
//! that is down but not draining still counts.
//!
//! 1. A draining leader hands leadership to a healthy voter (`I-N2`).
//! 2. While the shard has fewer than RF healthy voters, a caught-up learner
//!    that is not draining is promoted (`I-N3` steps 2–4). Caught up is the
//!    verified `can_promote_caught_up_learner`.
//! 3. Once RF healthy voters exist, the draining voter is removed entirely
//!    (step 5), when the verified `voter_removal_keeps_floor` admits it.
//!    Removal never precedes promotion, so the shard never holds fewer
//!    than RF voters.
//! 4. A draining learner is removed.
//!
//! A member that lost its disk is taken out as well, whatever the number of
//! voters: it is no voter that could be kept (I-L2;
//! `specs/escalations/2026-12-24-a-voter-that-lost-its-disk-still-votes.md`).
//! The shard's leader adds it again as a learner, and a shard that has fewer
//! voters than a drain would leave it promotes one that has caught up.
//!
//! A shard whose voters are every node (the bootstrap shard) has no learner
//! to promote; step 3 removes the target once the rest hold RF.
//!
//! Only so many shards change their voters for a drain at a time: [`DrainQueue`].
//!
//! A draining node does not lead the control plane ([`control_heir`]), and votes in it until it
//! has ended ([`spawn_self_eviction_watch`]).

use crate::cluster_control::state_machine::ControlStateMachine;
use kiseki_audit::{audit_text, AuditText, Reported};
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cluster_control::forced::admin::Word;
use crate::cluster_control::forced::ForcedRemoval;
use crate::cluster_control::splits::PreparedSplit;
use crate::drain_queue::{Claim, Claims, DrainQueue};
use crate::leaders::{takes_a_slot, Leaders};
use kiseki_chunk_cluster::ForNew;
use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::ShardId;
use kiseki_control::node_drain_kernel::{can_evict_draining_node, can_promote_caught_up_learner};
use kiseki_control::node_lifecycle::NodeState;
use kiseki_log::raft::MembershipView;
use kiseki_log::raft_shard_store::RaftShardStore;

/// Voters a shard keeps through a drain (ADR-026, `I-N3`).
pub(crate) const DRAIN_RF: usize = kiseki_control::shard_topology::SHARD_REPLICATION_FACTOR;
const _: () = assert!(DRAIN_RF >= kiseki_log::raft_shard_store::DRAINED_VOTERS);

/// How many healthy voters a drain leaves a shard: with fewer than its
/// `min_acks` it could take no writes (ADR-047 R3-2).
pub(crate) fn voters_to_keep(min_acks: usize) -> usize {
    DRAIN_RF.max(min_acks)
}

/// How often each node re-plans the shards it leads.
const DRAIN_TICK: Duration = Duration::from_millis(500);

/// One membership step for one shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainStep {
    /// Nothing to do (not the leader, no draining member, or waiting for a
    /// learner to catch up).
    Idle,
    /// Hand the leadership to a voter that stays (`I-N2`). [`Leaders::heir`] says to which.
    HandOver,
    /// Promote this caught-up learner to voter (`I-N3`).
    Promote(u64),
    /// Remove this draining member entirely.
    Remove(u64),
}

/// What a shard is short of, besides a drain.
#[derive(Clone, Debug, Default)]
pub(crate) struct Loss {
    /// Members that lost their disk.
    pub(crate) lost: BTreeSet<u64>,
    /// How many voters the shard is to have.
    pub(crate) placed: usize,
    /// Members whose turn to be removed comes after the others', the first of them first:
    /// their removal has failed, or another one has two admins' word (ADR-047 R3-13).
    pub(crate) later: Vec<u64>,
    /// Members that did not say which disk they have. One that lost it gets no vote as the member
    /// that it was.
    pub(crate) unknown: BTreeSet<u64>,
}

impl Loss {
    /// Which of `leaving` goes next.
    fn next<'a>(&self, leaving: impl Iterator<Item = &'a u64>) -> Option<u64> {
        let leaving: Vec<u64> = leaving.copied().collect();
        let first = leaving.iter().find(|n| !self.later.contains(n));
        let failed_first = || self.later.iter().find(|n| leaving.contains(n));
        first.or_else(failed_first).copied()
    }
}

/// How long one shard may hold up the others with a change that does not get
/// committed.
const FINISH_WITHIN: Duration = Duration::from_secs(5);

/// The next step for one shard, from its leader's view (pure).
pub(crate) fn plan(
    view: &MembershipView,
    draining: &BTreeSet<u64>,
    loss: &Loss,
    rf: usize,
) -> DrainStep {
    if view.leader != Some(view.local) {
        return DrainStep::Idle;
    }
    if let Some(gone) = loss.next(view.learners.intersection(&loss.lost)) {
        return DrainStep::Remove(gone);
    }
    if let Some(gone) = loss.next(view.voters.intersection(&loss.lost)) {
        // Without a majority that lost nothing no change can be committed.
        let sound = view.voters.difference(&loss.lost).count();
        return if sound * 2 > view.voters.len() {
            DrainStep::Remove(gone)
        } else {
            DrainStep::Idle
        };
    }
    let promote = || {
        let staying = view
            .learners
            .iter()
            .filter(|l| takes_a_slot(draining.contains(l)) && !loss.unknown.contains(l));
        let mut caught_up = staying.filter(|l| {
            let applied = view.matched.get(l).copied().unwrap_or(0);
            can_promote_caught_up_learner(applied, view.committed)
        });
        let next = caught_up.next();
        next.map_or(DrainStep::Idle, |l| DrainStep::Promote(*l))
    };
    let healthy: Vec<u64> = view
        .voters
        .iter()
        .copied()
        .filter(|v| !draining.contains(v))
        .collect();
    let draining_voters: Vec<u64> = view
        .voters
        .iter()
        .copied()
        .filter(|v| draining.contains(v))
        .collect();
    if draining_voters.is_empty() {
        // Voter slots are clear; drop any draining learner.
        let leaving = view.learners.iter().filter(|l| draining.contains(l));
        return loss.next(leaving).map_or_else(
            || {
                if healthy.len() < loss.placed {
                    promote()
                } else {
                    DrainStep::Idle
                }
            },
            DrainStep::Remove,
        );
    }
    if draining.contains(&view.local) {
        return if healthy.is_empty() {
            DrainStep::Idle
        } else {
            DrainStep::HandOver
        };
    }
    // I-N3: the proven floor check decides removal.
    if kiseki_control::node_drain_kernel::voter_removal_keeps_floor(
        u64::try_from(healthy.len()).unwrap_or(u64::MAX),
        u64::try_from(rf).unwrap_or(u64::MAX),
    ) {
        let next = loss.next(draining_voters.iter());
        return next.map_or(DrainStep::Idle, DrainStep::Remove);
    }
    promote()
}

/// [`plan`], held to the shard's base (GH #540). `holders` are the members
/// that have applied everything the log no longer has.
///
/// - A learner that holds no base is not promoted, however caught up its
///   Raft log is.
/// - A voter is not removed unless a majority of the voters left hold the
///   base. Pruning past a member asks the same at the moment it happens.
pub(crate) fn plan_keeping_base(
    view: &MembershipView,
    draining: &BTreeSet<u64>,
    loss: &Loss,
    rf: usize,
    holders: &BTreeSet<u64>,
) -> DrainStep {
    let mut view = view.clone();
    view.matched.retain(|n, _| holders.contains(n));
    match plan(&view, draining, loss, rf) {
        DrainStep::Remove(n) if view.voters.remove(&n) => {
            let holding = view.voters.intersection(holders).count();
            if holding * 2 > view.voters.len() {
                DrainStep::Remove(n)
            } else {
                DrainStep::Idle
            }
        }
        step => step,
    }
}

/// `step`, but no removal while the shard's `min_acks` is not known: too few
/// voters could be left. A promotion goes on, as the shard may be waiting for
/// one more voter to settle that number.
fn hold_removal(step: DrainStep, min_acks: Option<usize>) -> DrainStep {
    match step {
        DrainStep::Remove(_) if min_acks.is_none() => DrainStep::Idle,
        step => step,
    }
}

/// A voter that has been silent for longer is not given the control plane.
const HEIR_ANSWERED_WITHIN: Duration = Duration::from_secs(3);

/// Whether a voter of the control plane is there, `age` after its last answer.
fn answers(age: Option<Duration>) -> bool {
    age.is_some_and(|age| age < HEIR_ANSWERED_WITHIN)
}

/// F-O8: whether `node` may be evicted, as far as a group with fixed voters is concerned. It ends
/// then, and its seat is given up a little later, by a majority of `voters` of which it is no part
/// any more. `here` are those that answer. An evicted one that still has its seat (`gone`) comes
/// first: two seats at once may be the majority.
fn may_lose(node: u64, voters: &BTreeSet<u64>, here: &BTreeSet<u64>, gone: &BTreeSet<u64>) -> bool {
    let stay = voters.iter().filter(|v| **v != node && here.contains(v));
    !voters.contains(&node) || (voters.is_disjoint(gone) && stay.count() * 2 > voters.len())
}

/// To whom a draining leader of the control plane hands it. A drained node
/// has left the shards, and the leader of the control plane has to see in a
/// shard's log how its split went (ADR-033 §3a). Among the voters that
/// answer, the one that has most of the log gets it. `others` is
/// `(voter, last index, time since it answered)`.
fn control_heir(
    local: u64,
    draining: &BTreeSet<u64>,
    others: impl IntoIterator<Item = (u64, u64, Option<Duration>)>,
) -> Option<u64> {
    if !draining.contains(&local) {
        return None;
    }
    let others = others.into_iter().filter(|(v, _, _)| *v != local);
    let staying = others.filter(|(v, _, age)| !draining.contains(v) && answers(*age));
    staying
        .max_by_key(|(_, index, _)| *index)
        .map(|(v, _, _)| v)
}

/// Forced removals that run beside each other on one node: each takes most of a minute.
const FORCED_AT_ONCE: usize = 16;

/// What is under way in one shard, and whose removal has failed.
#[derive(Default)]
struct Turns {
    /// Whoever failed last is last, and so nobody waits for one that never gets out.
    failed: Vec<u64>,
    forced: Option<(u64, tokio::task::JoinHandle<()>)>,
    /// When this node last gave the shard away, or found nobody to give it to.
    gave: Option<Instant>,
}

/// Until the one that was named has been elected, or an election without it, the shard is
/// not given to another: the two would stand against each other.
const GIVE_AGAIN_AFTER: Duration = Duration::from_secs(3);

impl Turns {
    /// Whether the shard is to be given away now. If so it is not for some time.
    fn gives(&mut self, now: Instant) -> bool {
        let under_way = |at: Instant| now.duration_since(at) < GIVE_AGAIN_AFTER;
        let gives = !self.gave.is_some_and(under_way);
        if gives {
            self.gave = Some(now);
        }
        gives
    }

    fn failed(&mut self, node: u64) {
        self.failed.retain(|n| *n != node);
        self.failed.push(node);
    }

    /// Whether a forced removal is under way.
    fn forcing(&self) -> bool {
        let task = self.forced.as_ref();
        task.is_some_and(|(_, task)| !task.is_finished())
    }

    /// Those whose removal has failed, now that the shard has these `members`.
    fn later(&mut self, members: impl Fn(&u64) -> bool) -> Vec<u64> {
        // It ends when it ends: a removal that takes long has not had its turn for less.
        if let Some((node, _)) = self.forced.take_if(|(_, task)| task.is_finished()) {
            self.failed(node);
        }
        self.failed.retain(members);
        self.failed.clone()
    }
}

/// What `shard` is short of, by what its leader knows.
fn loss_of(
    store: &RaftShardStore,
    shard: ShardId,
    view: &MembershipView,
    keep: usize,
    turns: Option<&mut Turns>,
) -> Loss {
    let is_member = |n: &u64| view.voters.contains(n) || view.learners.contains(n);
    Loss {
        lost: store.lost_members(shard),
        placed: store.placed_voters(shard).min(keep),
        later: turns.map_or_else(Vec::new, |turns| turns.later(|n| is_member(n))),
        unknown: store.members_on_unknown_disks(shard),
    }
}

/// A node that is to be forced out of `shard` goes before the others that leave it: it
/// has two admins' word for an hour (ADR-047 R3-13).
fn first_the_forced(
    mut loss: Loss,
    requests: &[ForcedRemoval],
    shard: ShardId,
    view: &MembershipView,
    draining: &BTreeSet<u64>,
) -> Loss {
    let asked = requests
        .iter()
        .filter(|r| r.request.shards.contains_key(&shard.0));
    let forced: BTreeSet<u64> = asked.map(|r| r.request.node.0).collect();
    let mut waits = view.voters.intersection(&forced);
    if waits.any(|n| !loss.later.contains(n)) {
        let others = draining.difference(&forced);
        let others = others.filter(|n| !loss.later.contains(n)).copied();
        let others: Vec<u64> = others.collect();
        loss.later.extend(others);
    }
    loss
}

/// What the driver needs for a forced removal (ADR-047 R3-13).
pub(crate) struct ForcedRemovals {
    pub(crate) control: Arc<crate::cluster_control::OpenRaftControlStore>,
    pub(crate) registry: Arc<crate::cluster_control::hold_registry::ControlRaftRegistry>,
    pub(crate) admin: Arc<crate::cluster_control::forced::admin::ForcedAdmin>,
    pub(crate) audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    pub(crate) node_id: u64,
}

impl ForcedRemovals {
    /// The approved requests that hold, by this node's copy and clock. Each is confirmed
    /// again before anything is done.
    async fn approved(&self) -> Vec<ForcedRemoval> {
        let mut all = self.control.state().forced_removals().await;
        let now = kiseki_control::iam::wall_clock_ms();
        all.retain(|r| r.approved.is_some() && r.holds_at(now));
        all
    }

    /// Force the node of `removal` out of `shard`.
    fn force(
        &self,
        store: Arc<RaftShardStore>,
        shard: ShardId,
        removal: ForcedRemoval,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let node = removal.request.node.0;
        let (registry, admin) = (Arc::clone(&self.registry), Arc::clone(&self.admin));
        let (audit, recorder) = (Arc::clone(&self.audit), self.node_id);
        async move {
            use kiseki_log::traits::LogOps;
            let tenant = store.shard_health(shard).await.ok().map(|s| s.tenant_id);
            let word = Word::new(registry, admin, audit, recorder, removal, shard, tenant);
            let Some(shown) = word.shown() else { return };
            let forced = store.force_out(shard, node, &shown, &word).await;
            if let Err(e) = &forced {
                tracing::warn!(shard_id = %shard.0, node, error = %e, "forced removal failed");
            }
            word.ended(&forced).await;
        }
    }
}

fn membership_views(store: &RaftShardStore) -> HashMap<ShardId, MembershipView> {
    let view = |s| Some((s, store.membership_view(s)?));
    store.shard_ids().into_iter().filter_map(view).collect()
}

/// The shards that wait for each other (`I-SF4`). Two admins' word holds for an hour
/// (ADR-047 R3-13), so what they force waits for nobody.
fn views_in_line(
    store: &RaftShardStore,
    draining: &BTreeSet<u64>,
    requests: &[ForcedRemoval],
) -> HashMap<ShardId, MembershipView> {
    if draining.is_empty() {
        return HashMap::new();
    }
    let mut views = membership_views(store);
    let asked = |shard: &ShardId, r: &ForcedRemoval| r.request.shards.contains_key(&shard.0);
    views.retain(|shard, _| !requests.iter().any(|r| asked(shard, r)));
    views
}

/// Whether a step changes voters because one of them drains (`I-SF4`). A shard that lost a
/// member's disk waits for no drain, neither to be rid of that member nor to replace it.
fn is_queued(
    step: DrainStep,
    view: &MembershipView,
    draining: &BTreeSet<u64>,
    loss: &Loss,
) -> bool {
    match step {
        DrainStep::Promote(_) => {
            !view.voters.is_disjoint(draining) && view.voters.len() >= loss.placed
        }
        DrainStep::Remove(n) => view.voters.contains(&n) && !loss.lost.contains(&n),
        DrainStep::Idle | DrainStep::HandOver => false,
    }
}

/// The shard, if this node leads it and no vote is being moved there, and the claim to change it.
fn led_and_claimed(
    store: &RaftShardStore,
    claims: &Claims,
    shard: ShardId,
) -> Option<(MembershipView, Claim)> {
    let led = || {
        let view = store.membership_view(shard);
        view.filter(|view| view.leader == Some(view.local))
    };
    led()?;
    let claim = claims.claim(shard)?;
    // One may have been moved since the look above.
    Some((led()?, claim))
}

/// Run the driver on `store`'s runtime until the process exits.
///
/// The voters of a shard that is to take another one's keys stay until it has
/// them (ADR-034 §2a): the merge began because they have what it needs.
pub(crate) fn spawn(
    store: Arc<RaftShardStore>,
    control: Option<Arc<crate::cluster_control::OpenRaftControlStore>>,
    forced: Option<ForcedRemovals>,
    claims: Claims,
) {
    let handle = store.raft_runtime_handle();
    handle.spawn(async move {
        let mut turns: HashMap<ShardId, Turns> = HashMap::new();
        let mut queue = DrainQueue::default();
        loop {
            tokio::time::sleep(DRAIN_TICK).await;
            let draining = store.draining_nodes();
            let requests = match &forced {
                Some(forced) if !draining.is_empty() => forced.approved().await,
                _ => Vec::new(),
            };
            let shards = store.shard_ids();
            turns.retain(|shard, _| shards.contains(shard));
            let keep = |shard| voters_to_keep(store.shard_min_acks(shard).unwrap_or(0));
            let views = views_in_line(&store, &draining, &requests);
            let turn = queue.next(&views, &draining, keep, Instant::now());
            let mut leaders = Leaders::new(control.as_deref());
            for shard in shards {
                if turns.get(&shard).is_some_and(Turns::forcing) {
                    continue;
                }
                let Some((view, claim)) = led_and_claimed(&store, &claims, shard) else {
                    continue;
                };
                let finished = tokio::time::timeout(FINISH_WITHIN, store.finish_change(shard));
                if !matches!(finished.await, Ok(Ok(false))) {
                    continue;
                }
                let min_acks = store.shard_min_acks(shard);
                let keep = voters_to_keep(min_acks.unwrap_or(0));
                let loss = loss_of(&store, shard, &view, keep, turns.get_mut(&shard));
                let loss = first_the_forced(loss, &requests, shard, &view, &draining);
                let mut step = hold_removal(plan(&view, &draining, &loss, keep), min_acks);
                let waits = views.contains_key(&shard) && !turn.contains(&shard);
                if waits && is_queued(step, &view, &draining, &loss) {
                    continue;
                }
                if matches!(step, DrainStep::Promote(_) | DrainStep::Remove(_)) {
                    if let Some(control) = &control {
                        if control.state().merge_into(shard).await.is_some() {
                            continue;
                        }
                    }
                    let members: Vec<u64> = view.voters.union(&view.learners).copied().collect();
                    let Ok(holders) = store.base_holders(shard, &members).await else {
                        continue;
                    };
                    let wanted = step;
                    step = plan_keeping_base(&view, &draining, &loss, keep, &holders);
                    if step == DrainStep::Idle {
                        tracing::warn!(shard_id = %shard.0, ?wanted, ?holders,
                            "drain step waits: too few members would hold the shard's base");
                    }
                }
                if let (DrainStep::Remove(node), Some(forced)) = (step, &forced) {
                    let asked = requests.iter().find(|r| r.request.node.0 == node);
                    let asked = asked.filter(|r| r.request.shards.contains_key(&shard.0));
                    if let Some(asked) = asked.filter(|_| view.voters.contains(&node)) {
                        let running = turns.values().filter(|t| t.forcing()).count();
                        if running < FORCED_AT_ONCE {
                            let force = forced.force(Arc::clone(&store), shard, asked.clone());
                            // If it fails, it is tried again after the others.
                            let turns = turns.entry(shard).or_default();
                            let force = async move {
                                let _claim = claim;
                                force.await;
                            };
                            turns.forced = Some((node, tokio::spawn(force)));
                        }
                        continue;
                    }
                }
                if step == DrainStep::HandOver
                    && !turns.entry(shard).or_default().gives(Instant::now())
                {
                    continue;
                }
                let res = match step {
                    DrainStep::Idle => continue,
                    DrainStep::HandOver => leaders.hand_over(&store, shard, &draining).await,
                    DrainStep::Promote(n) => store.promote_learner(shard, n).await,
                    // I-V3 (adversary F2): a voter is sealed and its intents
                    // incorporated before it is removed.
                    DrainStep::Remove(n) => store.seal_and_remove_member(shard, n).await,
                };
                match res {
                    Ok(()) => tracing::info!(shard_id = %shard.0, ?step, "drain step applied"),
                    Err(e) => {
                        tracing::warn!(shard_id = %shard.0, ?step, error = %e, "drain step failed");
                        if let DrainStep::Remove(node) = step {
                            turns.entry(shard).or_default().failed(node);
                        }
                    }
                }
            }
        }
    });
}

/// ADR-035 phase 3: a draining node is evictable once no shard lists it
/// as voter or learner, or has it as its leader. `views` must cover every
/// shard (pure). An empty `views` proves nothing, so it is not evictable.
pub(crate) fn evictable(target: u64, views: &[MembershipView]) -> bool {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let without =
        |v: &&MembershipView| !v.voters.contains(&target) && !v.learners.contains(&target);
    let led = |v: &&MembershipView| v.leader == Some(target);
    !views.is_empty()
        && can_evict_draining_node(
            NodeState::Draining.as_u8(),
            count(views.iter().filter(without).count()),
            count(views.len()),
            count(views.iter().filter(led).count()),
        )
}

/// D28k (`I-N5`): the next slot move for one chunk row, as `(slot, from,
/// to)` (pure). `from` is the first draining node in the placement; `to`
/// is the highest-ranked node (rendezvous order over `nodes`) that is not
/// draining (evicted nodes stay in the draining set) and holds no slot of
/// this chunk. `None` when nothing in the placement drains, or no node can
/// take the slot.
pub(crate) fn plan_relocation(
    chunk_id: &kiseki_common::ids::ChunkId,
    placement: &[u64],
    nodes: &[u64],
    draining: &BTreeSet<u64>,
) -> Option<(u32, u64, u64)> {
    let (slot, from) = placement
        .iter()
        .enumerate()
        .find(|(_, n)| draining.contains(n))?;
    let to = kiseki_chunk_cluster::pick_placement(chunk_id, nodes, nodes.len())
        .into_iter()
        .find(|n| takes_a_slot(draining.contains(n)) && !placement.contains(n))?;
    Some((u32::try_from(slot).ok()?, *from, to))
}

/// D28k (`I-N5`): whether any live chunk row still names `target` in its
/// placement (pure). Tombstoned rows are not counted: their fragments are
/// reclaimable, so a drain does not move them.
pub(crate) fn chunks_name(
    target: u64,
    rows: &[(
        kiseki_common::ids::OrgId,
        kiseki_common::ids::ChunkId,
        kiseki_log::raft::state_machine::ClusterChunkStateEntry,
    )],
) -> bool {
    rows.iter()
        .any(|(_, _, e)| !e.tombstoned && e.placement.contains(&target))
}

/// Chunk moves one node starts per tick, across the shards it leads.
const RELOCATIONS_PER_TICK: usize = 16;

/// Bound on one slot copy, so a hung peer cannot stall the evacuator.
const COPY_TIMEOUT: Duration = Duration::from_secs(30);

/// What the chunk evacuator needs besides the shard store.
pub(crate) struct ChunkEvacuation {
    /// Who can take a piece, and how the cluster stores new chunks. A row can say another
    /// form.
    pub nodes: ClusterNodes,
    /// Presence probe, with the local node included.
    pub oracle: Arc<dyn kiseki_chunk_cluster::FragmentAvailabilityOracle>,
    /// Copies a fragment between nodes, the local node included.
    pub repairer: Arc<dyn kiseki_chunk_cluster::Repairer>,
}

/// Copy slot `slot` of a chunk to `to`, then confirm `to` holds it.
async fn copy_slot(
    ev: &ChunkEvacuation,
    (tenant, chunk_id): (kiseki_common::ids::OrgId, kiseki_common::ids::ChunkId),
    entry: &kiseki_log::raft::state_machine::ClusterChunkStateEntry,
    slot: u32,
    to: u64,
) -> Result<(), String> {
    let i = usize::try_from(slot).map_err(|e| e.to_string())?;
    let strategy =
        kiseki_chunk_cluster::stored_as(entry.placement.len(), ForNew::now(&ev.nodes).form)
            .strategy;
    if let kiseki_chunk_cluster::EcStrategy::Ec { .. } = strategy {
        let healthy: Vec<(u64, u32)> = entry
            .placement
            .iter()
            .enumerate()
            .filter_map(|(j, n)| Some((*n, u32::try_from(j).ok()?)))
            .collect();
        let len = usize::try_from(entry.original_len).unwrap_or(0);
        ev.repairer
            .repair_ec(tenant, chunk_id, &healthy, (to, slot), strategy, len)
            .await?;
        // `check` probes position j for fragment j: put `to` at `slot`.
        let mut probe = entry.placement.clone();
        probe[i] = to;
        let present = ev.oracle.check(chunk_id, &probe).await;
        return if present.get(i).copied().unwrap_or(false) {
            Ok(())
        } else {
            Err(format!("fragment {slot} not found on node {to} after copy"))
        };
    }
    // Replication: any holder is a source; the draining node first.
    let mut sources = vec![entry.placement[i]];
    sources.extend(entry.placement.iter().filter(|n| **n != entry.placement[i]));
    let mut last = String::from("no source");
    for src in sources {
        match ev.repairer.repair(tenant, chunk_id, src, to).await {
            Ok(()) => {
                last.clear();
                break;
            }
            Err(e) => last = e,
        }
    }
    if !last.is_empty() {
        return Err(last);
    }
    if ev.oracle.check_replicas(chunk_id, &[to]).await.first() == Some(&true) {
        Ok(())
    } else {
        Err(format!("replica not found on node {to} after copy"))
    }
}

/// One evacuation pass over the shards this node leads: up to
/// [`RELOCATIONS_PER_TICK`] chunk slots copied off draining nodes and
/// relocated (D28k, `I-N5`).
async fn evacuate_once(store: &RaftShardStore, ev: &ChunkEvacuation, draining: &BTreeSet<u64>) {
    use kiseki_log::traits::LogOps;
    let mut budget = RELOCATIONS_PER_TICK;
    let nodes = ev.nodes.who_may_get();
    for shard in store.shard_ids() {
        if budget == 0 {
            return;
        }
        let Some(view) = store.membership_view(shard) else {
            continue;
        };
        // A draining node hands its leadership off (I-N2); a shard it still
        // appears to lead is a stale view (it was removed), so it moves
        // nothing.
        if view.leader != Some(view.local) || draining.contains(&view.local) {
            continue;
        }
        // It would refuse each move (ADR-034 §2b). The other shard has the rows in a moment.
        let counts = store.counts(shard).await;
        if !counts.is_ok_and(|c| !c.are_being_taken()) {
            continue;
        }
        let Ok(rows) = store.cluster_chunk_state_iter(shard).await else {
            continue;
        };
        for (tenant, chunk_id, entry) in rows {
            if budget == 0 {
                return;
            }
            if entry.tombstoned {
                continue;
            }
            let Some((slot, from, to)) =
                plan_relocation(&chunk_id, &entry.placement, nodes.ids(), draining)
            else {
                continue;
            };
            budget -= 1;
            tracing::debug!(shard_id = %shard.0, ?chunk_id, slot, from, to,
                placement = ?entry.placement, "chunk evacuation: copying slot");
            let copied = tokio::time::timeout(
                COPY_TIMEOUT,
                copy_slot(ev, (tenant, chunk_id), &entry, slot, to),
            )
            .await
            .unwrap_or_else(|_| Err(format!("copy timed out after {COPY_TIMEOUT:?}")));
            if let Err(e) = copied {
                tracing::warn!(shard_id = %shard.0, ?chunk_id, slot, from, to, error = %e,
                    "chunk evacuation: copy failed; retried next tick");
                continue;
            }
            match store
                .relocate_chunk_fragment(shard, tenant, chunk_id, slot, from, to)
                .await
            {
                Ok(true) => tracing::info!(shard_id = %shard.0, ?chunk_id, slot, from, to,
                    "chunk slot relocated off draining node (I-N5)"),
                Ok(false) => tracing::debug!(shard_id = %shard.0, ?chunk_id, slot,
                    "chunk relocation no-op: the row changed meanwhile"),
                Err(e) => tracing::warn!(shard_id = %shard.0, ?chunk_id, slot, error = %e,
                    "chunk relocation proposal failed; retried next tick"),
            }
        }
    }
}

/// Run the chunk evacuator (D28k, `I-N5`): while any node drains, each
/// shard leader copies the chunk slots its rows place on a draining node
/// to a node that is not draining, then relocates the slot.
pub(crate) fn spawn_chunk_evacuator(store: Arc<RaftShardStore>, ev: ChunkEvacuation) {
    let handle = store.raft_runtime_handle();
    handle.spawn(async move {
        loop {
            tokio::time::sleep(DRAIN_TICK).await;
            let draining = store.draining_nodes();
            if draining.is_empty() {
                continue;
            }
            tracing::debug!(?draining, "chunk evacuation: tick");
            evacuate_once(&store, &ev, &draining).await;
        }
    });
}

/// Every shard's chunk rows, read from this node's applied state: `None`
/// for a shard that cannot be read. After a merge the rows of the lower shard
/// are the upper one's, whose replica here can be behind: then they are in
/// neither, and that is `None`, too (ADR-034 §2b).
async fn chunk_rows_by_shard(store: &RaftShardStore) -> Vec<Option<ChunkRows>> {
    use kiseki_log::traits::LogOps;
    let gone_to = async |shard| store.counts(shard).await.map(|c| c.gone_to());
    let mut before = Vec::new();
    for shard in store.shard_ids() {
        let gone = gone_to(shard).await.ok();
        let is_known = match gone {
            Some(Some(to)) => store.has_counts_of(to, shard).await,
            Some(None) => true,
            None => false,
        };
        before.push((shard, gone.filter(|_| is_known)));
    }
    let mut out = Vec::new();
    for (shard, _) in &before {
        out.push(store.cluster_chunk_state_iter(*shard).await.ok());
    }
    // One that gave them away meanwhile had them no more when it was read, perhaps.
    for ((shard, before), rows) in before.iter().zip(&mut out) {
        if before.is_none() || gone_to(*shard).await.ok() != *before {
            *rows = None;
        }
    }
    out
}

/// One shard's `cluster_chunk_state` rows.
type ChunkRows = Vec<(
    kiseki_common::ids::OrgId,
    kiseki_common::ids::ChunkId,
    kiseki_log::raft::state_machine::ClusterChunkStateEntry,
)>;

/// Which nodes the shards are on, as this node knows it.
struct Slots {
    views: Vec<MembershipView>,
    /// The splits that are about to make a shard.
    splits: Vec<PreparedSplit>,
    /// Whether the control plane knows of a shard that has no view here. A
    /// split's shard can be recorded before this node has opened it.
    unseen: bool,
}

impl Slots {
    /// The views come first: a shard that is recorded in between is unseen.
    async fn read(store: &RaftShardStore, state: &ControlStateMachine) -> Self {
        let views = membership_views(store);
        let (made, splits) = state.shards_and_splits().await;
        Self {
            unseen: !made.iter().all(|s| views.contains_key(s)),
            views: views.into_values().collect(),
            splits,
        }
    }
}

/// D28k (`I-N5`), pure: a draining node may be evicted only when no shard
/// keeps it in its Raft membership and no live chunk row places a slot on
/// it. A shard whose members or rows could not be read counts as naming it.
/// I-L17: nor while a shard that a split is about to make has a slot on it.
fn drain_complete(target: u64, slots: &Slots, rows_by_shard: &[Option<ChunkRows>]) -> bool {
    let member = |p: &PreparedSplit| p.members.iter().any(|m| m.0 == target);
    !slots.unseen
        && evictable(target, &slots.views)
        && !slots.splits.iter().any(member)
        && rows_by_shard
            .iter()
            .all(|rows| rows.as_ref().is_some_and(|r| !chunks_name(target, r)))
}

/// I-N6: a node lifecycle transition (or a refused one) as a system-scoped
/// audit event. `recorder` is the node writing it; the timestamp is left
/// at zero because `AuditOps::append` fills it (ADR-057 §4).
pub(crate) fn node_lifecycle_event(
    recorder: u64,
    actor: &'static str,
    description: AuditText,
) -> kiseki_audit::event::AuditEvent {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    kiseki_audit::event::AuditEvent {
        sequence: kiseki_common::ids::SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 0,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(recorder),
            },
            wall: WallTime {
                millis_since_epoch: 0,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type: kiseki_audit::event::AuditEventType::AdminAction,
        tenant_id: None,
        actor: actor.into(),
        description,
        origin_node: None,
    }
}

/// What the evictor does for one draining node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvictorAction {
    /// No shard holds the node and no live chunk is placed on it: evict
    /// it (ADR-035 phase 3, `I-N5`).
    Evict,
    /// The drain made no progress within the bound: abort it (ADR-035
    /// 2026-12-13 and 2026-12-29 amendments). Replacements already made stay (I-N7).
    Abort,
    /// Keep waiting.
    Wait,
}

/// Decide for one draining node (pure). `evictable` covers both the Raft
/// slots and the chunk placements (D28k).
pub(crate) fn evictor_action(
    evictable: bool,
    waited: Duration,
    timeout: Duration,
) -> EvictorAction {
    if evictable {
        EvictorAction::Evict
    } else if waited >= timeout {
        EvictorAction::Abort
    } else {
        EvictorAction::Wait
    }
}

/// The drain bound: `KISEKI_DRAIN_TIMEOUT_SECS`, default 30 minutes. A
/// tunable (policy), not a safety rule: the safety rule is that a learner
/// that has not caught up is never promoted.
fn drain_timeout() -> Duration {
    std::env::var("KISEKI_DRAIN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(30 * 60), Duration::from_secs)
}

/// Since when each drain has made no progress, as the leader of the control plane saw it, and
/// the least that was left until then, if that could be told yet.
type StandsSince = HashMap<u64, (Instant, Option<usize>)>;

/// For how long nothing more has left `node`, on which `left` shards and chunks are. A drain
/// that goes on is not given up, however much there is to move. While two admins are `asked`
/// to force it out, the time does not run, and begins anew after that (ADR-047 R3-13).
/// While it cannot be told how much is `left`, the time runs on.
fn stands_for(stands: &mut StandsSince, node: u64, left: Option<usize>, asked: bool) -> Duration {
    let now = Instant::now();
    let (since, least) = stands.entry(node).or_insert((now, None));
    let goes_on = left.is_some_and(|left| least.is_none_or(|least| left < least));
    if goes_on {
        *least = left;
    }
    if asked || goes_on {
        *since = now;
    }
    since.elapsed()
}

/// On how many shards and chunks `target` still is. `None`: some shard cannot be read, and to
/// count without it would hide all that leaves after that.
fn left_on(target: u64, slots: &Slots, rows_by_shard: &[Option<ChunkRows>]) -> Option<usize> {
    if slots.unseen {
        return None;
    }
    let has = |v: &&MembershipView| v.voters.contains(&target) || v.learners.contains(&target);
    let mut left = slots.views.iter().filter(has).count();
    for rows in rows_by_shard {
        let on_it = |(_, _, e): &&(
            _,
            _,
            kiseki_log::raft::state_machine::ClusterChunkStateEntry,
        )| { !e.tombstoned && e.placement.contains(&target) };
        left += rows.as_ref()?.iter().filter(on_it).count();
    }
    Some(left)
}

/// What `action` proposes for `node`, and what the record of it says. `None`: nothing yet.
fn transition(
    action: EvictorAction,
    node: kiseki_common::ids::NodeId,
    timeout: Duration,
) -> Option<(crate::cluster_control::ControlCommand, AuditText)> {
    use crate::cluster_control::ControlCommand;
    Some(match action {
        EvictorAction::Wait => return None,
        EvictorAction::Evict => (
            ControlCommand::SetNodeEvicted { node_id: node },
            audit_text![
                "node ",
                node,
                ": Draining -> Evicted (no shard or chunk holds it)"
            ],
        ),
        EvictorAction::Abort => (
            ControlCommand::SetNodeDraining {
                node_id: node,
                draining: false,
            },
            audit_text![
                "node ",
                node,
                ": Draining -> Active (drain aborted: no progress within ",
                timeout.as_secs(),
                "s)"
            ],
        ),
    })
}

/// Run the evictor: on the control-plane leader, propose `SetNodeEvicted`
/// for each draining node no shard holds any more. Every node hosts every
/// shard (D28g stage 1), so the leader's local views cover them all. `recorders` are the voters of
/// the audit log.
pub(crate) fn spawn_evictor(
    store: Arc<RaftShardStore>,
    control: Arc<crate::cluster_control::OpenRaftControlStore>,
    audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    recorders: impl Fn() -> BTreeSet<u64> + Send + 'static,
) {
    let handle = store.raft_runtime_handle();
    let timeout = drain_timeout();
    handle.spawn(async move {
        // Local, not replicated: a new control leader restarts the clock,
        // which only lengthens the bound.
        let mut stands = StandsSince::new();
        // Whose eviction waits, and was told.
        let mut held = BTreeSet::new();
        loop {
            tokio::time::sleep(DRAIN_TICK).await;
            let m = {
                use openraft::type_config::async_runtime::WatchReceiver;
                control.raft().metrics().borrow_watched().clone()
            };
            if m.current_leader != Some(m.id) {
                stands.clear();
                continue;
            }
            let state = control.state();
            let draining = state.draining_nodes().await;
            let leaving = draining.iter().map(|n| n.0).collect();
            let voters: BTreeSet<u64> = m.membership_config.membership().voter_ids().collect();
            let others = m.replication.iter().flatten();
            let others = others.filter(|(v, _)| voters.contains(v));
            let others = others.map(|(v, matched)| {
                let at = m.heartbeat.as_ref().and_then(|h| h.get(v)?.as_ref());
                let age = at.map(|at| openraft::Instant::elapsed(&**at));
                (*v, matched.as_ref().map_or(0, |l| l.index), age)
            });
            let others: Vec<_> = others.collect();
            let here = others.iter().filter(|(_, _, age)| answers(*age));
            let here: BTreeSet<u64> = here.map(|o| o.0).chain([m.id]).collect();
            if let Some(heir) = control_heir(m.id, &leaving, others) {
                tracing::info!(heir, "this node drains: handing the control plane over");
                if let Err(e) = control.raft().trigger().transfer_leader(heir).await {
                    tracing::warn!(heir, error = %e, "control plane not handed over");
                }
                continue;
            }
            let evicted = state.evicted_nodes().await;
            let asked = state.forced_removals().await;
            let now = kiseki_control::iam::wall_clock_ms();
            let asked = asked.into_iter().filter(|r| r.holds_at(now));
            let asked: BTreeSet<_> = asked.map(|r| r.request.node).collect();
            let slots = Slots::read(&store, &state).await;
            let draining = state.draining_nodes().await;
            stands.retain(|n, _| draining.contains(&kiseki_common::ids::NodeId(*n)));
            for node in draining {
                if evicted.contains(&node) {
                    continue;
                }
                // D28k (`I-N5`): no slot and no live chunk placement.
                let rows = chunk_rows_by_shard(&store).await;
                let left = left_on(node.0, &slots, &rows);
                let stands_for = stands_for(&mut stands, node.0, left, asked.contains(&node));
                let done = drain_complete(node.0, &slots, &rows);
                let action = evictor_action(done, stands_for, timeout);
                let gone = evicted.iter().map(|n| n.0).collect();
                let may_go = [&voters, &recorders()]
                    .iter()
                    .all(|group| may_lose(node.0, group, &here, &gone));
                if action == EvictorAction::Evict && !may_go {
                    if held.insert(node.0) {
                        tracing::warn!(
                            node = node.0,
                            ?voters,
                            ?here,
                            "drained, and not evicted yet: the control plane or the audit log \
                             would be without a majority, or still counts a node evicted before"
                        );
                    }
                    continue;
                }
                held.remove(&node.0);
                let Some((cmd, description)) = transition(action, node, timeout) else {
                    continue;
                };
                if action == EvictorAction::Abort {
                    tracing::warn!(
                        node = node.0,
                        timeout_secs = timeout.as_secs(),
                        ?left,
                        "drain made no progress within the bound: aborting (ADR-035)"
                    );
                }
                let applied = recorded_transition(audit.as_ref(), m.id, &description, async {
                    control
                        .submit(cmd)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
                .await;
                if applied && matches!(action, EvictorAction::Evict) {
                    tracing::info!(node = node.0, "drained node evicted (ADR-035 phase 3)");
                    // The next one is judged anew.
                    break;
                }
            }
        }
    });
}

/// I-N6 under route (a) (`theorem.md` §4 (A); D29d(d), 2026-12-19): commit
/// `"<description>: requested"`, then propose, then record the outcome.
/// If the request record is refused, nothing is proposed and the next tick
/// tries again. Returns whether the proposal committed.
async fn recorded_transition<Fut>(
    audit: &(dyn kiseki_audit::AuditOps + Send + Sync),
    recorder: u64,
    description: &AuditText,
    propose: Fut,
) -> bool
where
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if let Err(e) = audit
        .append_committed(node_lifecycle_event(
            recorder,
            "control-plane",
            audit_text![description, ": requested"],
        ))
        .await
    {
        tracing::warn!(error = %e, "{description}: audit log refused the record; not proposed");
        return false;
    }
    let (applied, outcome) = match propose.await {
        Ok(()) => (true, audit_text![description, ": applied"]),
        Err(e) => {
            tracing::warn!(error = %e, "drain lifecycle proposal failed");
            (false, audit_text![description, ": refused: ", Reported(e)])
        }
    };
    if let Err(e) = audit
        .append_committed(node_lifecycle_event(recorder, "control-plane", outcome))
        .await
    {
        tracing::warn!(error = %e, "audit: lifecycle outcome record failed");
    }
    applied
}

/// ADR-035: an Evicted node serves no traffic. Every node watches the
/// replicated control state for its own id among the evicted nodes and, on
/// seeing it, exits the process with status 0. The eviction is a committed
/// control-plane entry, durable on this node's own log, so a restarted
/// evicted node replays it and exits again before its front doors serve
/// for long (D28k exit, as the 2026-12-18 architect pass recommended).
/// Status 0: eviction is the intended end of a node, so a supervisor set
/// to restart on failure leaves it down. Before that `evicted` is told, and the node has a
/// moment to hand over its records of operations (I-NG7): nobody else has them.
///
/// The groups with fixed voters hear of every evicted node here (`seats`), and take its vote once
/// it does not answer: a seat of a node that is gone for good would count against the majority.
pub(crate) fn spawn_self_eviction_watch(
    node_id: u64,
    control: Arc<crate::cluster_control::OpenRaftControlStore>,
    handle: &tokio::runtime::Handle,
    evicted: tokio::sync::watch::Sender<bool>,
    seats: Vec<kiseki_raft::Left>,
) {
    let me = kiseki_common::ids::NodeId(node_id);
    handle.spawn(async move {
        loop {
            let gone = control.state().evicted_nodes().await;
            for group in &seats {
                group.note(gone.iter().map(|node| node.0).collect());
            }
            if gone.contains(&me) {
                tracing::warn!(
                    node = node_id,
                    "this node is Evicted (ADR-035): it serves no traffic; exiting"
                );
                evicted.send_replace(true);
                tokio::time::sleep(EVICTED_STOP).await;
                std::process::exit(0);
            }
            tokio::time::sleep(SELF_EVICTION_TICK).await;
        }
    });
}

/// How long an evicted node has to stop. Its recorder closes at once, so no operation is
/// carried out meanwhile that would have to be recorded.
const EVICTED_STOP: Duration = Duration::from_secs(10);

/// How often a node checks whether it has been evicted.
const SELF_EVICTION_TICK: Duration = Duration::from_millis(500);

#[cfg(test)]
mod tests {
    use super::*;

    fn view(
        local: u64,
        voters: &[u64],
        learners: &[u64],
        matched: &[(u64, u64)],
    ) -> MembershipView {
        MembershipView {
            local,
            leader: Some(local),
            voters: voters.iter().copied().collect(),
            learners: learners.iter().copied().collect(),
            matched: matched.iter().copied().collect(),
            committed: 10,
            joint: false,
        }
    }

    fn set(ids: &[u64]) -> BTreeSet<u64> {
        ids.iter().copied().collect()
    }

    /// I-L2: a voter that lost its disk goes, though three are the least a
    /// drain leaves, and the shard gets its third voter back.
    #[test]
    fn a_member_that_lost_its_disk_is_replaced() {
        let none = set(&[]);
        let loss = |lost: &[u64]| Loss {
            lost: set(lost),
            placed: 3,
            ..Loss::default()
        };
        let all = view(1, &[1, 2, 3], &[], &[(2, 10), (3, 10)]);
        assert_eq!(plan(&all, &none, &loss(&[]), 3), DrainStep::Idle);
        assert_eq!(plan(&all, &none, &loss(&[3]), 3), DrainStep::Remove(3));
        let behind = view(1, &[1, 2], &[3], &[(2, 10), (3, 4)]);
        assert_eq!(plan(&behind, &none, &loss(&[]), 3), DrainStep::Idle);
        let back = view(1, &[1, 2], &[3], &[(2, 10), (3, 10)]);
        assert_eq!(plan(&back, &none, &loss(&[]), 3), DrainStep::Promote(3));
        // It loses its new disk too, or is drained: another one is promoted.
        assert_eq!(plan(&back, &none, &loss(&[3]), 3), DrainStep::Remove(3));
        assert_eq!(plan(&back, &set(&[3]), &loss(&[]), 3), DrainStep::Remove(3));
        let more = view(1, &[1, 2], &[3, 4], &[(2, 10), (3, 4), (4, 10)]);
        assert_eq!(plan(&more, &none, &loss(&[]), 3), DrainStep::Promote(4));
        // What a node other than the leader sees does not count.
        let mut follower = all.clone();
        follower.leader = Some(2);
        assert_eq!(plan(&follower, &none, &loss(&[3]), 3), DrainStep::Idle);
    }

    /// ADR-047 R3-13: a drain is not given up while two admins decide about it.
    #[test]
    fn a_drain_waits_for_two_admins() {
        let hour = Duration::from_secs(3600);
        let long_ago = Instant::now().checked_sub(hour).unwrap();
        let mut stands = StandsSince::from([(5, (long_ago, Some(7)))]);
        assert!(stands_for(&mut stands, 5, Some(7), false) >= hour);
        assert!(stands_for(&mut stands, 5, Some(7), true) < Duration::from_secs(60));
        let after = stands_for(&mut stands, 5, Some(7), false);
        assert!(after < Duration::from_secs(60), "it has its time again");
    }

    /// `I-SF4` makes shards wait, and a node can have many chunks: to be slow is no reason to
    /// give up.
    #[test]
    fn a_drain_that_goes_on_is_not_given_up() {
        let hour = Duration::from_secs(3600);
        let long_ago = Instant::now().checked_sub(hour).unwrap();
        let mut stands = StandsSince::from([(5, (long_ago, Some(7)))]);
        assert!(stands_for(&mut stands, 5, Some(6), false) < Duration::from_secs(60));
        // What comes and goes again is no progress.
        stands.insert(5, (long_ago, Some(6)));
        assert!(stands_for(&mut stands, 5, Some(8), false) >= hour);
        assert!(stands_for(&mut stands, 5, Some(6), false) >= hour);
        // One that cannot be told is none either, and hides none that comes after it.
        assert!(stands_for(&mut stands, 5, None, false) >= hour);
        assert!(stands_for(&mut stands, 5, Some(5), false) < Duration::from_secs(60));
        assert!(stands_for(&mut stands, 6, None, false) < Duration::from_secs(60));
        stands.insert(6, (long_ago, None));
        assert!(stands_for(&mut stands, 6, Some(9), false) < Duration::from_secs(60));
    }

    /// A shard that lost a member's disk waits for no drain, and neither does what leaves the
    /// voters as they are.
    #[test]
    fn only_voters_of_a_drain_are_queued() {
        let all = view(1, &[1, 2, 3], &[4], &[]);
        let lost = |nodes: &[u64]| Loss {
            lost: set(nodes),
            ..Loss::default()
        };
        let queued =
            |step, draining: &[u64], loss: &Loss| is_queued(step, &all, &set(draining), loss);
        assert!(queued(DrainStep::Promote(4), &[3], &lost(&[])));
        assert!(queued(DrainStep::Remove(3), &[3], &lost(&[])));
        assert!(!queued(DrainStep::Remove(3), &[3], &lost(&[3])));
        assert!(!queued(DrainStep::Remove(4), &[4], &lost(&[])));
        assert!(!queued(DrainStep::Promote(4), &[], &lost(&[])));
        assert!(!queued(DrainStep::HandOver, &[1], &lost(&[])));
        // The one with the lost disk is out: until it is replaced, one more that fails ends
        // the majority.
        let of_three = Loss {
            placed: 3,
            ..Loss::default()
        };
        let two = view(1, &[1, 2], &[4], &[]);
        let next = DrainStep::Promote(4);
        assert!(!is_queued(next, &two, &set(&[2]), &of_three));
        assert!(is_queued(next, &all, &set(&[2]), &of_three));
    }

    /// A hand-over takes a moment, and so does it to find somebody.
    #[test]
    fn a_shard_is_not_given_away_twice_at_once() {
        let mut turns = Turns::default();
        let now = Instant::now();
        assert!(turns.gives(now));
        assert!(!turns.gives(now + DRAIN_TICK));
        assert!(!turns.gives(now + 5 * DRAIN_TICK));
        assert!(turns.gives(now + GIVE_AGAIN_AFTER));
        assert!(!turns.gives(now + GIVE_AGAIN_AFTER + DRAIN_TICK));
    }

    /// What cannot be read is not nothing.
    #[test]
    fn how_much_is_left_is_told_only_if_every_shard_is_read() {
        let mut slots = Slots {
            views: vec![
                view(1, &[1, 2, 3], &[4], &[]),
                view(1, &[1, 2, 4], &[], &[]),
            ],
            splits: Vec::new(),
            unseen: false,
        };
        let rows = || Some(Vec::new());
        assert_eq!(left_on(3, &slots, &[rows(), rows()]), Some(1));
        assert_eq!(left_on(4, &slots, &[rows(), rows()]), Some(2));
        assert_eq!(left_on(3, &slots, &[rows(), None]), None);
        slots.unseen = true;
        assert_eq!(left_on(3, &slots, &[rows(), rows()]), None);
    }

    /// ADR-047 R3-13: a removal that fails does not keep the next one waiting, and a
    /// node that two admins force out goes first.
    #[test]
    fn a_failed_removal_lets_the_others_go_first() {
        let all = view(1, &[1, 2, 3, 4, 5], &[], &[(2, 10), (3, 10)]);
        let later = |nodes: &[u64]| Loss {
            later: nodes.to_vec(),
            ..Loss::default()
        };
        let leaving = set(&[4, 5]);
        let step = |loss: &Loss| plan(&all, &leaving, loss, 3);
        assert_eq!(step(&later(&[])), DrainStep::Remove(4));
        assert_eq!(step(&later(&[4])), DrainStep::Remove(5));
        assert_eq!(step(&later(&[4, 5])), DrainStep::Remove(4), "again");
        assert_eq!(step(&later(&[5, 4])), DrainStep::Remove(5), "in turn");
        let mut turns = Turns::default();
        for failed in [4, 5, 4, 9] {
            turns.failed(failed);
        }
        assert_eq!(turns.later(|n| *n != 9), [5, 4], "9 is out");
        let lost = Loss {
            lost: set(&[4, 5]),
            ..later(&[4])
        };
        assert_eq!(plan(&all, &set(&[]), &lost, 3), DrainStep::Remove(5));

        let shard = ShardId(uuid::Uuid::from_u128(1));
        let request = |shards: &[u128]| ForcedRemoval {
            number: 7,
            request: crate::cluster_control::forced::ForcedRequest {
                node: kiseki_common::ids::NodeId(5),
                reason: String::new(),
                proposer: String::new(),
                at_ms: 0,
                shards: shards
                    .iter()
                    .map(|n| {
                        (
                            uuid::Uuid::from_u128(*n),
                            crate::cluster_control::forced::Shown::default(),
                        )
                    })
                    .collect(),
                beyond_help: BTreeSet::new(),
            },
            approved: None,
        };
        let first = |loss: Loss, shards: &[u128]| {
            step(&first_the_forced(
                loss,
                &[request(shards)],
                shard,
                &all,
                &leaving,
            ))
        };
        assert_eq!(first(later(&[]), &[1]), DrainStep::Remove(5));
        assert_eq!(
            first(later(&[]), &[2]),
            DrainStep::Remove(4),
            "not this shard"
        );
        assert_eq!(
            first(later(&[5]), &[1]),
            DrainStep::Remove(4),
            "it has just failed"
        );
    }

    /// With half of the voters gone no change can be committed, and what the
    /// others hold is not known to be all: that is for the operator.
    #[test]
    fn a_shard_that_lost_half_is_left_alone() {
        for (voters, lost) in [(&[1, 2][..], &[2][..]), (&[1, 2, 3], &[2, 3])] {
            let lost = Loss {
                lost: set(lost),
                placed: 3,
                ..Loss::default()
            };
            let step = plan(&view(1, voters, &[], &[]), &set(&[]), &lost, 3);
            assert_eq!(step, DrainStep::Idle, "{voters:?}");
        }
    }

    /// GH #540: a voter that is gone is taken out only if a majority of the
    /// others hold what the log no longer has.
    #[test]
    fn a_lost_voter_goes_only_if_the_base_stays() {
        let all = view(1, &[1, 2, 3], &[], &[(2, 10), (3, 10)]);
        let lost = Loss {
            lost: set(&[3]),
            placed: 3,
            ..Loss::default()
        };
        let step = |holders: &[u64]| plan_keeping_base(&all, &set(&[]), &lost, 3, &set(holders));
        assert_eq!(step(&[1, 2]), DrainStep::Remove(3));
        assert_eq!(step(&[1]), DrainStep::Idle);
    }

    /// Everything is where it is looked for; keeps how a copy was made.
    #[derive(Default)]
    struct How(std::sync::Mutex<Vec<(&'static str, kiseki_common::ids::OrgId)>>);

    #[async_trait::async_trait]
    impl kiseki_chunk_cluster::FragmentAvailabilityOracle for How {
        async fn check(&self, _: kiseki_common::ids::ChunkId, nodes: &[u64]) -> Vec<bool> {
            vec![true; nodes.len()]
        }
    }

    #[async_trait::async_trait]
    impl kiseki_chunk_cluster::Repairer for How {
        async fn repair(
            &self,
            whose: kiseki_common::ids::OrgId,
            _: kiseki_common::ids::ChunkId,
            _: u64,
            _: u64,
        ) -> Result<(), String> {
            self.0.lock().unwrap().push(("whole", whose));
            Ok(())
        }

        async fn repair_ec(
            &self,
            whose: kiseki_common::ids::OrgId,
            _: kiseki_common::ids::ChunkId,
            _: &[(u64, u32)],
            _: (u64, u32),
            _: kiseki_chunk_cluster::EcStrategy,
            _: usize,
        ) -> Result<(), String> {
            self.0.lock().unwrap().push(("fragment", whose));
            Ok(())
        }
    }

    /// I-L5: a drain in a cluster that has grown moves whole copies of what
    /// was stored as whole copies, and fragments of the rest.
    #[tokio::test]
    async fn a_drain_moves_a_chunk_in_the_form_it_was_stored() {
        let how = Arc::new(How::default());
        let ev = ChunkEvacuation {
            nodes: crate::cluster_nodes::numbered(1..=7),
            oracle: Arc::clone(&how) as _,
            repairer: Arc::clone(&how) as _,
        };
        // Each as whose it was: a copy of a segment of the audit log counts as one.
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));
        let log = kiseki_common::ids::OrgId::CLUSTER;
        for (slots, whose) in [(3, tenant), (6, log)] {
            let row = kiseki_log::raft::state_machine::ClusterChunkStateEntry {
                refcount: 1,
                placement: (1..=slots).collect(),
                tombstoned: false,
                created_ms: 0,
                original_len: 512,
                relocated: false,
            };
            let chunk = kiseki_common::ids::ChunkId([1; 32]);
            copy_slot(&ev, (whose, chunk), &row, 1, 7)
                .await
                .expect("copied");
        }
        assert_eq!(
            *how.0.lock().unwrap(),
            [("whole", tenant), ("fragment", log)]
        );
    }

    /// GH #540: a member that pruning did not wait for can have the whole
    /// Raft log and still lack the base.
    /// A draining node gives the control plane to the voter that stays and
    /// has most of its log.
    /// I-L17: a shard that is about to be made keeps its members.
    #[test]
    fn a_member_of_a_shard_being_made_is_not_evicted() {
        use kiseki_common::ids::{NodeId, ShardId};
        let split = PreparedSplit {
            number: 1,
            namespace_id: "ns".into(),
            source: ShardId(uuid::Uuid::from_u128(1)),
            new: ShardId(uuid::Uuid::from_u128(2)),
            midpoint: [0x80; 32],
            leader: NodeId(1),
            members: vec![NodeId(1), NodeId(2)],
        };
        let mut slots = slots(view(1, &[1, 3, 4], &[], &[]));
        assert!(drain_complete(2, &slots, &[]));
        slots.splits.push(split);
        assert!(!drain_complete(2, &slots, &[]));
        slots.splits.clear();
        slots.unseen = true;
        assert!(!drain_complete(2, &slots, &[]));
    }

    fn slots(view: MembershipView) -> Slots {
        Slots {
            views: vec![view],
            splits: vec![],
            unseen: false,
        }
    }

    /// A split is recorded, and this node has not opened its shard yet: who
    /// its voters are is not known here.
    #[tokio::test]
    async fn a_recorded_shard_that_is_not_open_here_is_unseen() {
        use crate::cluster_control::commands::ShardRecord;
        use crate::cluster_control::ControlCommand;
        use kiseki_common::ids::{NodeId, OrgId, ShardId};
        let id = |n| ShardId(uuid::Uuid::from_u128(n));
        let store = RaftShardStore::new(1, std::collections::BTreeMap::new(), None);
        let config = kiseki_log::ShardConfig::default();
        store.create_shard(id(1), OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
        let state = ControlStateMachine::new();
        let namespace = |name: &str, shard_id| ControlCommand::CreateNamespace {
            namespace_id: name.into(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            shards: vec![ShardRecord {
                shard_id,
                range_start: [0; 32],
                range_end: [0xff; 32],
                leader_node: NodeId(1),
                members: vec![NodeId(1)],
            }],
            fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
        };
        state.apply_for_tests(&namespace("open", id(1))).await;
        let before = Slots::read(&store, &state).await;
        assert!(!before.unseen && before.views.len() == 1);
        state.apply_for_tests(&namespace("not yet", id(2))).await;
        assert!(Slots::read(&store, &state).await.unseen);
        // Its runtime must not end in async code.
        std::mem::forget(store);
    }

    #[test]
    fn a_draining_leader_of_the_control_plane_has_an_heir() {
        let now = Some(Duration::ZERO);
        let others = [(2, 9, now), (3, 7, now), (4, 8, now)];
        let heir = |draining: &[u64]| control_heir(1, &set(draining), others);
        assert_eq!(heir(&[]), None);
        assert_eq!(heir(&[2]), None, "another node drains");
        assert_eq!(heir(&[1]), Some(2));
        assert_eq!(heir(&[1, 2]), Some(4));
        assert_eq!(heir(&[1, 2, 3, 4]), None);
        let silent = [
            (2, 9, None),
            (3, 7, now),
            (4, 8, Some(HEIR_ANSWERED_WITHIN)),
        ];
        assert_eq!(control_heir(1, &set(&[1]), silent), Some(3));
        assert_eq!(
            control_heir(1, &set(&[1, 3]), silent),
            None,
            "nobody answers"
        );
    }

    /// F-O8: two nodes that end at once can be one too many.
    #[test]
    fn a_node_is_evicted_when_the_others_are_a_majority_without_it() {
        let six = set(&[1, 2, 3, 4, 5, 6]);
        assert!(may_lose(6, &six, &six, &set(&[])));
        assert!(!may_lose(5, &six, &six, &set(&[6])), "6 has its seat still");
        let five = set(&[1, 2, 3, 4, 5]);
        assert!(may_lose(5, &five, &five, &set(&[6])), "6 has given it up");
        // Two are down for another reason.
        assert!(!may_lose(3, &five, &set(&[1, 2, 3]), &set(&[])));
        assert!(
            may_lose(5, &five, &set(&[1, 2, 3]), &set(&[])),
            "down itself"
        );
        assert!(may_lose(7, &five, &set(&[1, 2, 3]), &set(&[])), "no voter");
        assert!(!may_lose(2, &set(&[1, 2]), &set(&[1, 2]), &set(&[])));
    }

    #[test]
    fn a_drain_keeps_the_base_with_a_majority_of_the_voters() {
        let step = |v: &MembershipView, draining: &[u64], holders: &[u64]| {
            plan_keeping_base(v, &set(draining), &Loss::default(), 3, &set(holders))
        };
        // Learners 4 and 5 are caught up in Raft; only 5 holds the base.
        let v = view(1, &[1, 2, 3], &[4, 5], &[(4, 10), (5, 10)]);
        assert_eq!(
            plan(&v, &set(&[2]), &Loss::default(), 3),
            DrainStep::Promote(4)
        );
        assert_eq!(step(&v, &[2], &[1, 2, 3, 5]), DrainStep::Promote(5));
        assert_eq!(step(&v, &[2], &[1, 2, 3]), DrainStep::Idle);
        // Every node votes, 4 and 5 were left out: without 1 and 2 the base
        // would be with 3 alone.
        let v = view(3, &[1, 2, 3, 4, 5], &[], &[]);
        assert_eq!(step(&v, &[1, 2], &[1, 2, 3]), DrainStep::Idle);
        assert_eq!(step(&v, &[1, 2], &[1, 2, 3, 4]), DrainStep::Remove(1));
        // The voter that lacks the base can go, and so can a learner.
        let v = view(1, &[1, 2, 3, 4], &[], &[]);
        assert_eq!(step(&v, &[3], &[1, 2]), DrainStep::Remove(3));
        let v = view(1, &[1, 2, 3], &[4], &[]);
        assert_eq!(step(&v, &[4], &[]), DrainStep::Remove(4));
    }

    /// I-N3: promote before remove, and only a caught-up learner.
    #[test]
    fn a_draining_voter_is_replaced_by_a_caught_up_learner_before_removal() {
        let d = set(&[2]);
        // 3 voters, one draining: promote the caught-up learner 5, not 4.
        let v = view(1, &[1, 2, 3], &[4, 5], &[(4, 3), (5, 10)]);
        assert_eq!(plan(&v, &d, &Loss::default(), 3), DrainStep::Promote(5));
        // After promotion 3 healthy voters exist: now remove the target.
        let v = view(1, &[1, 2, 3, 5], &[4], &[(4, 3)]);
        assert_eq!(plan(&v, &d, &Loss::default(), 3), DrainStep::Remove(2));
        // No caught-up learner: wait, never drop below RF.
        let v = view(1, &[1, 2, 3], &[4], &[(4, 3)]);
        assert_eq!(plan(&v, &d, &Loss::default(), 3), DrainStep::Idle);
        // One whose disk is not known gets no vote: it may have lost it.
        let v = view(1, &[1, 2, 3], &[4, 5], &[(4, 10), (5, 10)]);
        let unknown = |ids: &[u64]| Loss {
            unknown: set(ids),
            ..Loss::default()
        };
        assert_eq!(plan(&v, &d, &unknown(&[4]), 3), DrainStep::Promote(5));
        assert_eq!(plan(&v, &d, &unknown(&[4, 5]), 3), DrainStep::Idle);
    }

    /// ADR-047 R3-2: a shard keeps as many voters as its writes need.
    #[test]
    fn a_drain_leaves_the_voters_that_a_write_needs() {
        assert_eq!([0, 2, 4].map(voters_to_keep), [3, 3, 4]);
        let v = view(1, &[1, 2, 3, 4], &[], &[]);
        let step = |min_acks| plan(&v, &set(&[4]), &Loss::default(), voters_to_keep(min_acks));
        assert_eq!(step(2), DrainStep::Remove(4));
        assert_eq!(step(4), DrainStep::Idle);
        assert_eq!(hold_removal(step(2), Some(2)), DrainStep::Remove(4));
        assert_eq!(hold_removal(step(2), None), DrainStep::Idle);
        let promote = DrainStep::Promote(5);
        assert_eq!(hold_removal(promote, None), promote);
    }

    /// I-N2: a draining leader transfers leadership first.
    #[test]
    fn a_draining_leader_hands_off_first() {
        let v = view(2, &[1, 2, 3], &[4], &[(4, 10)]);
        assert_eq!(
            plan(&v, &set(&[2]), &Loss::default(), 3),
            DrainStep::HandOver
        );
    }

    /// ADR-035 phase 3: evictable only once no shard holds the node at
    /// all, and never from an empty view.
    #[test]
    fn a_node_is_evictable_only_when_no_shard_holds_it() {
        let a = view(1, &[1, 3, 4], &[5, 6], &[]);
        let b = view(1, &[1, 3, 4], &[2], &[]);
        assert!(evictable(2, std::slice::from_ref(&a)));
        assert!(!evictable(2, &[a.clone(), b]));
        assert!(!evictable(2, &[]));
        // I-N2: nor while a member still takes it for the leader.
        assert!(!evictable(2, &[view(2, &[1, 3, 4], &[], &[])]));
    }

    /// D28k (`I-N5`): the first draining slot moves to the best-ranked node
    /// that neither drains nor already holds a slot; nothing moves when no
    /// slot drains or no node can take it.
    #[test]
    fn a_draining_slot_moves_to_a_free_node_that_is_not_draining() {
        let c = kiseki_common::ids::ChunkId([3; 32]);
        let nodes = [1, 2, 3, 4, 5, 6, 7];
        let placement = [1, 2, 3, 4, 5, 6];
        // Only node 7 is free: slot 1 (node 2) goes there.
        assert_eq!(
            plan_relocation(&c, &placement, &nodes, &set(&[2])),
            Some((1, 2, 7))
        );
        // No draining node in the placement.
        assert_eq!(plan_relocation(&c, &placement, &nodes, &set(&[7])), None);
        // The only free node also drains: nowhere to go.
        assert_eq!(plan_relocation(&c, &placement, &nodes, &set(&[2, 7])), None);
        // The target follows rendezvous order over the free nodes.
        let nodes = [1, 2, 3, 4, 5];
        let to = plan_relocation(&c, &[1, 2, 3], &nodes, &set(&[2])).map(|m| m.2);
        let ranked = kiseki_chunk_cluster::pick_placement(&c, &nodes, nodes.len());
        let best = ranked.into_iter().find(|n| *n == 4 || *n == 5);
        assert_eq!(to, best);
    }

    /// D28k (`I-N5`): a live row naming the node blocks eviction; a
    /// tombstoned one does not.
    #[test]
    fn only_live_chunk_rows_hold_a_node() {
        use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
        let row = |placement: Vec<u64>, tombstoned| {
            (
                kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1)),
                kiseki_common::ids::ChunkId([1; 32]),
                ClusterChunkStateEntry {
                    refcount: 1,
                    placement,
                    tombstoned,
                    ..ClusterChunkStateEntry::default()
                },
            )
        };
        assert!(chunks_name(2, &[row(vec![1, 2, 3], false)]));
        assert!(!chunks_name(2, &[row(vec![1, 2, 3], true)]));
        assert!(!chunks_name(2, &[row(vec![1, 4, 3], false)]));
        assert!(!chunks_name(2, &[]));
    }

    /// ADR-034 §2b: the rows of a merged shard can be in neither replica of this node.
    #[tokio::test(flavor = "multi_thread")]
    async fn rows_on_their_way_from_a_merged_shard_hold_every_node() {
        use kiseki_common::ids::{NodeId, OrgId};
        std::env::set_var("KISEKI_MIN_ACKS", "1");
        let dir = tempfile::tempdir().unwrap();
        let store = RaftShardStore::new(
            1,
            std::collections::BTreeMap::new(),
            Some(dir.path().into()),
        );
        let of = |n| ShardId(uuid::Uuid::from_u128(n));
        let (lower, upper, tenant) = (of(5), of(6), OrgId(uuid::Uuid::nil()));
        for shard in [lower, upper] {
            store.create_shard(
                shard,
                tenant,
                NodeId(1),
                kiseki_log::ShardConfig::default(),
                None,
            );
            store.initialize_shard_async(shard).await.unwrap();
            while !store.is_shard_leader(shard) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let mut middle = [0; 32];
        middle[0] = 0x80;
        store.tell_range(lower, [0; 32], middle).await.unwrap();
        store.tell_range(upper, middle, [0xff; 32]).await.unwrap();
        let known = async || {
            let rows = chunk_rows_by_shard(&store).await;
            rows.iter().filter(|rows| rows.is_some()).count()
        };
        assert_eq!(known().await, 2);
        store.begin_merge(lower, 1, upper).await.unwrap();
        let mut said = Ok(());
        // What is settled lags the clock.
        for _ in 0..3000 {
            said = store.join(upper, lower).await;
            if store.has_joined(upper, lower).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(store.has_joined(upper, lower).await, "{said:?}");
        store.seal_counts(lower, 1).await.unwrap();
        assert_eq!(known().await, 2, "the lower one still has them");
        // The other one is behind.
        store.end_split(lower, 1).await.unwrap();
        assert!(store.counts(upper).await.unwrap().taking().is_some());
        assert_eq!(known().await, 1);
        // Its runtime must not end in async code.
        std::mem::forget(store);
    }

    /// D28k (`I-N5`): the evictor's condition. With no Raft slot left, a
    /// live chunk row on the node, or a shard that cannot be read, still
    /// holds it. Before 2026-12-19 dropping the chunk clause from the
    /// evictor survived every test: the scenario's evacuation always
    /// finished before the voter removals.
    #[test]
    fn eviction_waits_for_the_chunks_as_well_as_the_slots() {
        use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
        let row = |placement: Vec<u64>| {
            (
                kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1)),
                kiseki_common::ids::ChunkId([1; 32]),
                ClusterChunkStateEntry {
                    refcount: 1,
                    placement,
                    ..ClusterChunkStateEntry::default()
                },
            )
        };
        let no_slot = slots(view(1, &[1, 3, 4], &[], &[]));
        assert!(
            evictable(2, &no_slot.views),
            "fixture: node 2 holds no slot"
        );
        assert!(drain_complete(
            2,
            &no_slot,
            &[Some(vec![row(vec![1, 3, 4])])],
        ));
        assert!(
            !drain_complete(2, &no_slot, &[Some(vec![row(vec![1, 2, 4])])]),
            "a live chunk slot on the node must hold its eviction"
        );
        assert!(
            !drain_complete(2, &no_slot, &[Some(Vec::new()), None]),
            "an unreadable shard must hold its eviction"
        );
        let slot = slots(view(1, &[1, 2, 3], &[], &[]));
        assert!(!drain_complete(2, &slot, &[Some(Vec::new())]));
    }

    /// ADR-035 amendment: evict when done, abort past the bound, else wait.
    #[test]
    fn the_evictor_evicts_aborts_or_waits() {
        let t = Duration::from_secs(60);
        assert_eq!(
            evictor_action(true, Duration::from_secs(90), t),
            EvictorAction::Evict
        );
        assert_eq!(
            evictor_action(false, Duration::from_secs(60), t),
            EvictorAction::Abort
        );
        assert_eq!(
            evictor_action(false, Duration::from_secs(59), t),
            EvictorAction::Wait
        );
    }

    /// A shard with every node voting drops the target once RF remain; a
    /// draining learner is removed; a follower does nothing.
    #[test]
    fn all_voter_shards_learners_and_followers() {
        let v = view(1, &[1, 2, 3, 4, 5, 6], &[], &[]);
        assert_eq!(
            plan(&v, &set(&[2]), &Loss::default(), 3),
            DrainStep::Remove(2)
        );
        let v = view(1, &[1, 3, 4], &[2], &[]);
        assert_eq!(
            plan(&v, &set(&[2]), &Loss::default(), 3),
            DrainStep::Remove(2)
        );
        let mut v = view(1, &[1, 2, 3], &[4], &[(4, 10)]);
        v.leader = Some(3);
        assert_eq!(plan(&v, &set(&[2]), &Loss::default(), 3), DrainStep::Idle);
    }

    use kiseki_audit::testing::RefusingAudit;

    /// D29d(d), route (a), for I-N6: an eviction or abort the audit log
    /// cannot record is not proposed; with a working log it is recorded
    /// before and after.
    #[tokio::test]
    async fn a_lifecycle_transition_the_audit_log_cannot_record_is_not_proposed() {
        let proposed = std::sync::atomic::AtomicBool::new(false);
        let propose = || async {
            proposed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };
        let desc = "node 5: Draining -> Evicted (no shard or chunk holds it)";
        assert!(!recorded_transition(&RefusingAudit, 1, &desc.into(), propose()).await);
        assert!(
            !proposed.load(std::sync::atomic::Ordering::SeqCst),
            "an unrecorded eviction was proposed"
        );

        let log = kiseki_audit::store::AuditLog::new();
        assert!(recorded_transition(&log, 1, &desc.into(), propose()).await);
        assert!(proposed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            !recorded_transition(&log, 1, &desc.into(), async {
                Err("not leader".to_owned())
            })
            .await
        );
        let descs: Vec<String> = kiseki_audit::AuditOps::query(
            &log,
            &kiseki_audit::store::AuditQuery {
                tenant_id: None,
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 10,
                event_type: None,
            },
        )
        .into_iter()
        .map(|e| e.description.into_string())
        .collect();
        assert_eq!(
            descs,
            vec![
                format!("{desc}: requested"),
                format!("{desc}: applied"),
                format!("{desc}: requested"),
                format!("{desc}: refused: not leader"),
            ]
        );
    }
}
