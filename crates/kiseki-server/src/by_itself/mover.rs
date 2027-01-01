//! Each node does this for the shards that it leads ([`super::moves`] says what).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_audit::{audit_text, AuditText};
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_log::raft::MembershipView;
use kiseki_log::{LogError, RaftShardStore};
use prometheus::{IntCounterVec, IntGaugeVec, Opts, Registry};

use super::moves::{self, Against, Here, Nodes, Of, OfVotes, Step};
use super::room::Question;
use super::waits::Rests;
use super::{Answer, Pace, Shards};
use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::state_machine::Topology;
use crate::cluster_control::OpenRaftControlStore;
use crate::drain_queue::{Claim, Claims, Due, Line};
use crate::leaders::Leaders;

/// So long the audit log may take. Meanwhile nobody else changes the members of the shard.
const RECORD_WITHIN: Duration = Duration::from_secs(30);

/// So long a learner has to be level with the leader once. Clients may write all the time.
const CATCHES_UP_WITHIN: Duration = Duration::from_secs(10);

/// The shards in which a voter is to give up its vote. They are neither split nor merged by
/// themselves before that.
#[derive(Clone, Default)]
pub(crate) struct Unfinished(Arc<Mutex<HashSet<ShardId>>>);

impl Unfinished {
    pub(super) fn has(&self, shard: ShardId) -> bool {
        self.0
            .lock()
            .lock_or_die("by_itself.unfinished")
            .contains(&shard)
    }

    pub(super) fn are(&self, shards: HashSet<ShardId>) {
        *self.0.lock().lock_or_die("by_itself.unfinished") = shards;
    }
}

/// What is told of it.
#[derive(Clone)]
pub(crate) struct Gauges {
    moved: IntCounterVec,
    slow: IntGaugeVec,
}

impl Gauges {
    /// # Errors
    /// A name is taken.
    pub(crate) fn register(registry: &Registry) -> Result<Self, prometheus::Error> {
        let moved = IntCounterVec::new(
            Opts::new(
                "kiseki_shard_votes_moved_total",
                "Votes that a node got or gave up in a shard that this node leads, because of its disk (change = given | taken).",
            ),
            &["change"],
        )?;
        let slow = IntGaugeVec::new(
            Opts::new(
                "kiseki_shards_on_slow_disks",
                "Shards that this node leads, and that have too few voters on fast disks or a leader on a slow one, by what is against a change.",
            ),
            &["reason"],
        )?;
        registry.register(Box::new(moved.clone()))?;
        registry.register(Box::new(slow.clone()))?;
        for change in ["given", "taken"] {
            moved.with_label_values(&[change]).inc_by(0);
        }
        let gauges = Self { moved, slow };
        gauges.show(&HashMap::new());
        Ok(gauges)
    }

    fn show(&self, held: &HashMap<ShardId, Against>) {
        for reason in Against::ALL {
            let shards = held.values().filter(|by| **by == reason).count();
            let shards = i64::try_from(shards).unwrap_or(i64::MAX);
            self.slow.with_label_values(&[reason.as_str()]).set(shards);
        }
    }
}

/// What a node needs to move votes.
#[derive(Clone)]
pub(crate) struct Mover {
    pub(crate) store: Arc<RaftShardStore>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    pub(crate) node_id: u64,
    pub(crate) gauges: Gauges,
    pub(crate) pace: Pace,
    pub(crate) here: Here,
    /// The shards whose members somebody is changing now.
    pub(crate) claims: Claims,
    pub(crate) unfinished: Unfinished,
}

/// What it remembers.
struct Memory {
    rests: Rests,
    line: Line,
    /// What the nodes said, and when they were asked.
    says: BTreeMap<u64, OfVotes>,
    asked: Option<Instant>,
    /// Since when this node leads a shard.
    leads: HashMap<ShardId, Instant>,
    /// Until when nothing is tried after a step that was not made, and what is against it.
    tried: HashMap<ShardId, (Instant, Against)>,
    steps: HashMap<ShardId, tokio::task::JoinHandle<Outcome>>,
    held: HashMap<ShardId, Against>,
}

/// A change of the voters that is to be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Change {
    shard: ShardId,
    step: Step,
    node: u64,
}

impl Mover {
    pub(crate) async fn run(self) {
        let mut memory = Memory {
            rests: Rests::new(self.pace.faster()),
            line: Line::default(),
            says: BTreeMap::new(),
            asked: None,
            leads: HashMap::new(),
            tried: HashMap::new(),
            steps: HashMap::new(),
            held: HashMap::new(),
        };
        let mut tick = tokio::time::interval(self.pace.look);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if memory
                .asked
                .is_none_or(|at| at.elapsed() >= self.pace.decide)
            {
                memory.asked = Some(Instant::now());
                let others: Vec<u64> = self.registry.other_nodes().collect();
                memory.says = self.ask(&others).await;
            }
            self.look(&mut memory).await;
        }
    }

    /// What `nodes` say of their disks. One that does not answer, or is of an older version, is
    /// not among them. This one always is.
    async fn ask(&self, nodes: &[u64]) -> BTreeMap<u64, OfVotes> {
        let question = Question {
            only_votes: true,
            ..Question::default()
        };
        let asked = nodes.iter().filter(|n| **n != self.node_id);
        let asked = asked.map(|node| {
            let question = &question;
            async move { (*node, super::ask(&self.registry, *node, question).await) }
        });
        let says = futures::future::join_all(asked).await;
        let says = says.into_iter().filter_map(|(node, answer)| match answer {
            Answer::Says(says) => Some((node, says.votes?)),
            Answer::IsOlder | Answer::Silent => None,
        });
        let mut says: BTreeMap<u64, OfVotes> = says.collect();
        says.insert(self.node_id, self.here.says());
        says
    }

    /// One look at all shards, and what is to be done for those that this node leads.
    async fn look(&self, memory: &mut Memory) {
        self.see_what_ended(memory).await;
        let map = self.control.state().topology().await;
        let now = Instant::now();
        let seen = self.see(&map, memory.says.clone());
        let voters = seen.shards.iter().map(|(shard, (view, want))| {
            let has_all = want.is_some_and(|want| view.voters.len() == want);
            (*shard, (view.voters.clone(), has_all))
        });
        memory.rests.look(&voters.collect(), now);
        let leads = |view: &MembershipView| view.leader == Some(view.local);
        let led = |shard: &ShardId| seen.shards.get(shard).is_some_and(|(view, _)| leads(view));
        memory.leads.retain(|shard, _| led(shard));
        for shard in seen.shards.keys().filter(|shard| led(shard)) {
            memory.leads.entry(*shard).or_insert(now);
        }
        memory.tried.retain(|_, (until, _)| now < *until);

        let next: Nexts = seen
            .shards
            .keys()
            .map(|shard| {
                (
                    *shard,
                    self.next(&seen, *shard, memory.rests.waits(*shard, now)),
                )
            })
            .collect();
        let unfinished = next
            .iter()
            .filter(|(_, next)| **next == Ok(Some(Step::Take)));
        self.unfinished
            .are(unfinished.map(|(shard, _)| *shard).collect());
        let running = memory.steps.keys().copied().collect();
        let nodes = u32::try_from(seen.nodes.count).unwrap_or(u32::MAX);
        let turn = memory
            .line
            .next(&due(&seen.shards, &next, &running), nodes, now);

        let mut held = HashMap::new();
        let mut leaders = Leaders::new(Some(&self.control));
        for (shard, next) in next.iter().filter(|(shard, _)| led(shard)) {
            let why = match next {
                Ok(None) => continue,
                Err(why) => Some(*why),
                Ok(Some(_)) if memory.steps.contains_key(shard) => Some(Against::Turn),
                Ok(Some(_)) if memory.tried.contains_key(shard) => {
                    memory.tried.get(shard).map(|(_, why)| *why)
                }
                Ok(Some(Step::Lead)) => self.hand_over(memory, &seen, *shard, &mut leaders).await,
                Ok(Some(_)) if !turn.contains(shard) => Some(Against::Turn),
                Ok(Some(step)) => self.begin(memory, &seen, *shard, *step).await,
            };
            if let Some(why) = why {
                held.insert(*shard, why);
                if memory.held.get(shard) != Some(&why) {
                    tracing::info!(shard_id = %shard.0, held_back_by = why.as_str(), "a shard has too few voters on fast disks, or a leader on a slow one");
                }
            }
        }
        self.gauges.show(&held);
        memory.held = held;
    }

    async fn see_what_ended(&self, memory: &mut Memory) {
        let ended = memory.steps.iter().filter(|(_, step)| step.is_finished());
        let ended: Vec<ShardId> = ended.map(|(shard, _)| *shard).collect();
        for shard in ended {
            let Some(step) = memory.steps.remove(&shard) else {
                continue;
            };
            let outcome = step.await.unwrap_or(Outcome::Failed);
            if let Some((rest, why)) = outcome.rests(&self.pace) {
                memory.tried.insert(shard, (Instant::now() + rest, why));
            }
        }
    }

    /// The shards of the map, and the nodes, as this node sees them.
    fn see(&self, map: &Topology, says: BTreeMap<u64, OfVotes>) -> Seen {
        let mapped = map.namespaces.iter().flat_map(|(_, _, shards)| shards);
        let mut shards = HashMap::new();
        for shard in mapped.map(|record| record.shard_id) {
            if let Some(view) = self.store.membership_view(shard) {
                let min_acks = self.store.shard_min_acks(shard);
                let keep = min_acks.map(crate::drain_driver::voters_to_keep);
                let want = keep.map(|keep| self.store.placed_voters(shard).min(keep));
                shards.insert(shard, (view, want));
            }
        }
        let leaves = self.store.draining_nodes();
        let mut nodes = Nodes {
            says,
            is_draining: leaves.iter().any(|n| !map.evicted.contains(&NodeId(*n))),
            leaves,
            ..Nodes::default()
        };
        let mut all = BTreeSet::new();
        for (view, _) in shards.values() {
            all.extend(view.voters.union(&view.learners).copied());
            for voter in &view.voters {
                *nodes.votes.entry(*voter).or_default() += 1;
            }
            if let Some(leader) = view.leader {
                *nodes.leads.entry(leader).or_default() += 1;
            }
        }
        nodes.count = all.difference(&nodes.leaves).count();
        Seen {
            shards,
            nodes,
            busy: Shards::of(map).busy,
            off: !map.by_itself.is_on(),
        }
    }

    fn next(&self, seen: &Seen, shard: ShardId, waits: bool) -> Result<Option<Step>, Against> {
        let (view, want) = &seen.shards[&shard];
        let maintenance = self.store.maintenance();
        let is_shut = maintenance.refuses_all() || maintenance.now().has(shard);
        let against = if seen.off || is_shut {
            Some(Against::Maintenance)
        } else if seen.busy.contains(&shard) {
            Some(Against::Another)
        } else {
            let lost = self.store.lost_members(shard);
            (!lost.is_empty()).then_some(Against::Lost)
        };
        let of = Of {
            view,
            want: *want,
            against,
            waits,
        };
        moves::next(&of, &seen.nodes)
    }

    /// This node, which is slow, lets a fast voter lead. Returns what is against it.
    async fn hand_over(
        &self,
        memory: &mut Memory,
        seen: &Seen,
        shard: ShardId,
        leaders: &mut Leaders<'_>,
    ) -> Option<Against> {
        let led = memory.leads.get(&shard).map(Instant::elapsed);
        if led.is_none_or(|led| led < moves::LEADS_FOR / self.pace.faster().max(1)) {
            return Some(Against::Waits);
        }
        let Some(_claim) = self.claims.claim(shard) else {
            return Some(Against::Another);
        };
        let nodes = &seen.nodes;
        let may = |n: u64| nodes.is_fast(n) && nodes.may_lead_more(n);
        match leaders
            .hand_over_to(&self.store, shard, &nodes.leaves, may)
            .await
        {
            Ok(to) => {
                tracing::info!(shard_id = %shard.0, to, "a voter on a fast disk is to lead a shard");
                None
            }
            Err(e) => {
                tracing::debug!(shard_id = %shard.0, error = %e, "a shard keeps its leader on a slow disk");
                Some(Against::Behind)
            }
        }
    }

    /// Begin a change of the voters, in a task of its own. Returns what is against it.
    async fn begin(
        &self,
        memory: &mut Memory,
        seen: &Seen,
        shard: ShardId,
        step: Step,
    ) -> Option<Against> {
        let Some(claim) = self.claims.claim(shard) else {
            return Some(Against::Another);
        };
        let changes = self.changes(seen, shard, step).await;
        if changes.is_empty() {
            return Some(Against::Behind);
        }
        let decided = Decided {
            mover: self.clone(),
            said: seen.nodes.says.clone(),
            _claim: claim,
        };
        let made = tokio::spawn(async move {
            let made = carry_out(&decided, &changes).await;
            if made == Outcome::Made {
                let label = if step == Step::Take { "taken" } else { "given" };
                decided.mover.gauges.moved.with_label_values(&[label]).inc();
            }
            made
        });
        memory.steps.insert(shard, made);
        Some(Against::Turn)
    }

    /// Whose vote it can be about, the best one first.
    async fn changes(&self, seen: &Seen, shard: ShardId, step: Step) -> Vec<Change> {
        let Some((view, _)) = seen.shards.get(&shard) else {
            return Vec::new();
        };
        let Some(holders) = self.holders(shard, view).await else {
            return Vec::new();
        };
        let nodes = match step {
            Step::Take => moves::who_gives_up(view, &seen.nodes, &holders),
            Step::Give => Vec::from_iter(moves::who_gets_it(view, &seen.nodes, &holders)),
            Step::Lead => Vec::new(),
        };
        let change = |node| Change { shard, step, node };
        nodes.into_iter().map(change).collect()
    }

    /// The members that hold the shard's base.
    async fn holders(&self, shard: ShardId, view: &MembershipView) -> Option<BTreeSet<u64>> {
        let members: Vec<u64> = view.voters.union(&view.learners).copied().collect();
        self.store.base_holders(shard, &members).await.ok()
    }
}

/// What one change needs of its node.
#[tonic::async_trait]
trait Does: Sync {
    /// Whether the change may still be made.
    async fn may_still(&self, change: Change) -> bool;
    /// Whether nothing stands in the way for a moment only. Can take a while.
    async fn is_ready(&self, change: Change) -> bool;
    /// Whether the change may still be made by what this node knows itself.
    async fn is_let(&self, change: Change) -> bool;
    /// Returns whether it is on record.
    async fn record(&self, what: AuditText) -> bool;
    async fn does(&self, change: Change) -> Result<(), LogError>;
}

/// A node, and what the others said when the change was decided on.
struct Decided {
    mover: Mover,
    said: BTreeMap<u64, OfVotes>,
    /// Nobody else changes the members of the shard meanwhile.
    _claim: Claim,
}

impl Decided {
    /// What this node sees now, if its shard is to take this step by that and by what the nodes
    /// `say`.
    async fn sees(&self, change: Change, says: BTreeMap<u64, OfVotes>) -> Option<Seen> {
        let mover = &self.mover;
        let map = mover.control.state().topology().await;
        let seen = mover.see(&map, says);
        let (view, _) = seen.shards.get(&change.shard)?;
        let goes_on = view.leader == Some(mover.node_id)
            && mover.next(&seen, change.shard, false) == Ok(Some(change.step));
        goes_on.then_some(seen)
    }
}

#[tonic::async_trait]
impl Does for Decided {
    /// The voters and the node have to say again that they take part; of the others counts what
    /// they `said`. It need not be the node that would be chosen now: who is furthest behind
    /// changes with each write.
    async fn may_still(&self, change: Change) -> bool {
        let Change { shard, step, node } = change;
        let mover = &self.mover;
        let Some(view) = mover.store.membership_view(shard) else {
            return false;
        };
        let asked: Vec<u64> = view.voters.iter().copied().chain([node]).collect();
        let now = mover.ask(&asked).await;
        let mut says = self.said.clone();
        says.retain(|node, _| !asked.contains(node));
        says.extend(now);
        let Some(seen) = self.sees(change, says).await else {
            return false;
        };
        let view = &seen.shards[&shard].0;
        let Some(holders) = mover.holders(shard, view).await else {
            return false;
        };
        match step {
            Step::Take => moves::may_give_up(view, &seen.nodes, &holders, node),
            Step::Give => moves::may_get_it(view, &seen.nodes, &holders, node),
            Step::Lead => false,
        }
    }

    async fn is_ready(&self, change: Change) -> bool {
        let Change { shard, step, node } = change;
        let store = &self.mover.store;
        if step == Step::Take {
            return store.can_do_without(shard, node).await;
        }
        is_level_within(CATCHES_UP_WITHIN, node, || store.membership_view(shard)).await
    }

    async fn is_let(&self, change: Change) -> bool {
        self.sees(change, self.said.clone()).await.is_some()
    }

    async fn record(&self, what: AuditText) -> bool {
        is_on_record(&*self.mover.audit, self.mover.node_id, what).await
    }

    async fn does(&self, change: Change) -> Result<(), LogError> {
        let Change { shard, step, node } = change;
        let store = &self.mover.store;
        match step {
            Step::Take => store.take_vote(shard, node).await,
            _ => store.promote_learner(shard, node).await,
        }
    }
}

/// Whether `node` has all that is committed once `within` this time.
async fn is_level_within(
    within: Duration,
    node: u64,
    view: impl Fn() -> Option<MembershipView>,
) -> bool {
    let until = Instant::now() + within;
    loop {
        if view().is_some_and(|view| moves::has_all(&view, node)) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What came of a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Made,
    /// Nothing was tried.
    NotNow,
    /// The audit log does not take the request, or the change was tried and not confirmed.
    Failed,
}

impl Outcome {
    /// For how long the shard rests, and what is shown of it. What was not tried can soon be
    /// possible; each try can leave two records.
    fn rests(self, pace: &Pace) -> Option<(Duration, Against)> {
        match self {
            Self::Made => None,
            Self::NotNow => Some((pace.decide, Against::Behind)),
            Self::Failed => Some((pace.stuck, Against::Failed)),
        }
    }
}

/// Make the first of `changes` that can be made now. On record first (`I-A7`).
async fn carry_out(does: &impl Does, changes: &[Change]) -> Outcome {
    let mut ready = None;
    for change in changes {
        if does.may_still(*change).await && does.is_ready(*change).await {
            ready = Some(*change);
            break;
        }
    }
    let Some(change) = ready else {
        return Outcome::NotNow;
    };
    let Change { shard, step, node } = change;
    let gets = match step {
        Step::Take => " gives up its vote in shard ",
        _ => " gets a vote in shard ",
    };
    let what = audit_text!["node ", node, gets, shard];
    let asks = ": requested by the cluster itself, because of its disk";
    if !does.record(audit_text![what.clone(), asks]).await {
        return Outcome::Failed;
    }
    // The record can take a while, and so can it until the node is ready.
    let goes = does.may_still(change).await && does.is_ready(change).await;
    if !goes || !does.is_let(change).await {
        let not = ": not done, as things have changed since";
        does.record(audit_text![what, not]).await;
        return Outcome::NotNow;
    }
    match does.does(change).await {
        Ok(()) => {
            tracing::info!(shard_id = %shard.0, node, ?step, "a vote was moved because of a disk");
            does.record(audit_text![what, ": done"]).await;
            Outcome::Made
        }
        // It can have been committed all the same.
        Err(e) => {
            tracing::warn!(shard_id = %shard.0, node, ?step, error = %e, "a vote was not moved, or that is not known");
            does.record(audit_text![what, ": not confirmed"]).await;
            Outcome::Failed
        }
    }
}

/// Write to the audit log what is said of a vote. Returns whether it is there.
async fn is_on_record(
    audit: &(dyn kiseki_audit::AuditOps + Send + Sync),
    node_id: u64,
    what: AuditText,
) -> bool {
    let event = crate::drain_driver::node_lifecycle_event(node_id, "shard-leader", what);
    let done = tokio::time::timeout(RECORD_WITHIN, audit.append_committed(event)).await;
    match done {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "the audit log does not take what is said of a vote");
            false
        }
        Err(_) => {
            tracing::warn!("the audit log does not take what is said of a vote in time");
            false
        }
    }
}

/// What is to be done with each shard next, or what is against it.
type Nexts = HashMap<ShardId, Result<Option<Step>, Against>>;

/// The shards whose voters change or are to change. One whose change is half made keeps its place,
/// and so does one that this node has begun with (`running`): the next one would begin beside it.
fn due(shards: &Shown, next: &Nexts, running: &HashSet<ShardId>) -> HashMap<ShardId, Due> {
    let due = next.iter().filter_map(|(shard, next)| {
        let view = &shards.get(shard)?.0;
        let begun = view.joint || running.contains(shard) || *next == Ok(Some(Step::Take));
        let members = (view.voters.clone(), view.learners.clone());
        (begun || *next == Ok(Some(Step::Give))).then_some((*shard, Due { members, begun }))
    });
    due.collect()
}

/// The shards of the maps, each with the number of voters that it is to have.
type Shown = HashMap<ShardId, (MembershipView, Option<usize>)>;

/// What a node sees at one moment.
struct Seen {
    /// The shards of the maps, each with the number of voters that it is to have.
    shards: Shown,
    nodes: Nodes,
    /// Those that are split or merged.
    busy: HashSet<ShardId>,
    /// The switch is off.
    off: bool,
}

#[cfg(test)]
mod tests {
    use kiseki_audit::testing::RefusingAudit;

    use super::*;

    const GIVE: Change = Change {
        shard: ShardId(uuid::Uuid::from_u128(1)),
        step: Step::Give,
        node: 4,
    };

    /// A node that answers each question as it is told, the last answer for good.
    struct Told {
        still: Mutex<Vec<bool>>,
        ready: Mutex<Vec<bool>>,
        is_let: bool,
        records: bool,
        works: bool,
        /// What it was asked to do, in order.
        log: Mutex<Vec<String>>,
    }

    impl Told {
        fn new() -> Self {
            Self {
                still: Mutex::new(vec![true]),
                ready: Mutex::new(vec![true]),
                is_let: true,
                records: true,
                works: true,
                log: Mutex::default(),
            }
        }

        fn next(of: &Mutex<Vec<bool>>) -> bool {
            let mut of = of.lock().unwrap();
            if of.len() > 1 {
                of.remove(0)
            } else {
                of[0]
            }
        }

        fn says(&self, what: &str) {
            self.log.lock().unwrap().push(what.to_owned());
        }

        /// What came of it, and what was done: a record by its end.
        async fn make(self) -> (Outcome, Vec<String>) {
            let other = Change { node: 3, ..GIVE };
            let outcome = carry_out(&self, &[GIVE, other]).await;
            (outcome, self.log.into_inner().unwrap())
        }
    }

    #[tonic::async_trait]
    impl Does for Told {
        async fn may_still(&self, _: Change) -> bool {
            Self::next(&self.still)
        }

        async fn is_ready(&self, _: Change) -> bool {
            Self::next(&self.ready)
        }

        async fn is_let(&self, _: Change) -> bool {
            self.is_let
        }

        async fn record(&self, what: AuditText) -> bool {
            let what = what.to_string();
            self.says(what.rsplit(": ").next().unwrap());
            self.records
        }

        async fn does(&self, change: Change) -> Result<(), LogError> {
            self.says(&format!("DONE for {}", change.node));
            let no = Err(LogError::Unavailable);
            self.works.then_some(()).map_or(no, Ok)
        }
    }

    const ASKS: &str = "requested by the cluster itself, because of its disk";
    const NOT: &str = "not done, as things have changed since";

    /// `I-A7`: nothing is done that is not on record first.
    #[tokio::test]
    async fn a_vote_is_moved_once_that_is_on_record() {
        let (outcome, log) = Told::new().make().await;
        assert_eq!(outcome, Outcome::Made);
        assert_eq!(log, [ASKS, "DONE for 4", "done"]);
        let silent = Told {
            records: false,
            ..Told::new()
        };
        let (outcome, log) = silent.make().await;
        assert_eq!((outcome, log), (Outcome::Failed, vec![ASKS.to_owned()]));
        let fails = Told {
            works: false,
            ..Told::new()
        };
        let (outcome, log) = fails.make().await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(log, [ASKS, "DONE for 4", "not confirmed"]);
    }

    /// What changes while it is recorded counts, and is no failure: the next look decides.
    #[tokio::test]
    async fn what_has_changed_meanwhile_stops_a_move() {
        let of = |still: &[bool], ready: &[bool]| Told {
            still: Mutex::new(still.to_vec()),
            ready: Mutex::new(ready.to_vec()),
            ..Told::new()
        };
        for early in [of(&[false], &[true]), of(&[true], &[false])] {
            let (outcome, log) = early.make().await;
            assert_eq!(outcome, Outcome::NotNow);
            assert!(log.is_empty(), "{log:?}");
        }
        let stopped = Told {
            is_let: false,
            ..Told::new()
        };
        let late = [
            of(&[true, false], &[true]),
            of(&[true], &[true, false]),
            stopped,
        ];
        for late in late {
            let (outcome, log) = late.make().await;
            assert_eq!(outcome, Outcome::NotNow);
            assert_eq!(log, [ASKS, NOT]);
        }
    }

    #[tokio::test]
    async fn if_the_best_one_is_not_ready_the_next_one_goes() {
        for (still, ready) in [
            (vec![true], vec![false, true]),
            (vec![false, true], vec![true]),
        ] {
            let told = Told {
                still: Mutex::new(still),
                ready: Mutex::new(ready),
                ..Told::new()
            };
            let (outcome, log) = told.make().await;
            assert_eq!(outcome, Outcome::Made);
            assert_eq!(log, [ASKS, "DONE for 3", "done"]);
        }
    }

    /// What was tried and did not work waits for long, what was not tried is looked at soon.
    #[test]
    fn a_shard_rests_after_a_try() {
        let rests = |outcome: Outcome| outcome.rests(&Pace::usual());
        let minutes = |n: u64| Duration::from_secs(n * 60);
        assert_eq!(rests(Outcome::Made), None);
        assert_eq!(rests(Outcome::NotNow), Some((minutes(1), Against::Behind)));
        assert_eq!(rests(Outcome::Failed), Some((minutes(10), Against::Failed)));
    }

    /// `I-SF4`: a shard with a half made change is one of those that change their voters.
    #[test]
    fn a_change_that_is_half_made_keeps_its_place() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let view = |voters: u64, joint| MembershipView {
            voters: (1..=voters).collect(),
            joint,
            ..MembershipView::default()
        };
        let all = [
            (1, view(3, false), Ok(Some(Step::Give))),
            (2, view(4, true), Err(Against::Another)),
            (3, view(4, false), Ok(Some(Step::Take))),
            (4, view(3, false), Ok(Some(Step::Lead))),
            (5, view(3, false), Err(Against::Another)),
            (6, view(3, false), Ok(None)),
        ];
        let shards: Shown = all
            .iter()
            .map(|(n, view, _)| (shard(*n), (view.clone(), Some(3))))
            .collect();
        let next: Nexts = all.iter().map(|(n, _, next)| (shard(*n), *next)).collect();
        let begun = |running: HashSet<ShardId>| {
            let due = due(&shards, &next, &running);
            let turn = Line::default().next(&due, 5, Instant::now());
            let begun = |n| due.get(&shard(n)).map(|due| due.begun);
            ([1, 2, 3, 4, 5, 6].map(begun), turn)
        };
        let (no, yes) = (Some(false), Some(true));
        let (due, turn) = begun(HashSet::new());
        assert_eq!(due, [no, yes, yes, None, None, None]);
        assert_eq!(turn, [shard(2)].into());
        // What this node has begun with is not to be seen in the members yet.
        let (due, turn) = begun([shard(1), shard(5)].into());
        assert_eq!(due, [yes, yes, yes, None, yes, None]);
        assert_eq!(turn, [shard(1)].into());
    }

    /// `I-SF3`: nobody votes before it has all that is committed.
    #[tokio::test]
    async fn a_learner_gets_a_vote_once_it_has_all() {
        let has = std::sync::atomic::AtomicU64::new(7);
        let grows = |by| {
            let view = MembershipView {
                local: 1,
                leader: Some(1),
                voters: [1].into(),
                learners: [4].into(),
                matched: [(4, has.fetch_add(by, std::sync::atomic::Ordering::Relaxed))].into(),
                committed: 10,
                joint: false,
            };
            Some(view)
        };
        let within = Duration::from_millis(50);
        assert!(!is_level_within(within, 4, || grows(0)).await);
        assert!(!is_level_within(within, 4, || None).await);
        assert!(is_level_within(Duration::from_secs(10), 4, || grows(1)).await);
    }

    #[tokio::test]
    async fn a_log_that_refuses_has_no_record() {
        let what = || audit_text!["node ", 4u64];
        assert!(!is_on_record(&RefusingAudit, 1, what()).await);
        assert!(is_on_record(&kiseki_audit::AuditLog::new(), 1, what()).await);
    }
}
