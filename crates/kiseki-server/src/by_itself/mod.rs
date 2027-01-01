//! Splits that begin by themselves (`I-L6`, `I-L11`, `I-SF4`; ADR-033 §3b), and [`merges`].
//!
//! Every node looks at how much the logs take in, and at which splits are made and given up.
//! The one that leads the control plane decides, once a minute, from its own copies. It then
//! asks every node, and reserves the split as `SplitShard` of an admin does. Everything after
//! that is the split driver's.

mod decide;
mod merges;
pub(crate) mod mover;
pub(crate) mod moves;
mod quiet;
mod rate;
pub(crate) mod room;
mod waits;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_audit::{audit_text, AuditText};
use kiseki_common::ids::{NamespaceId, NodeId, OrgId, ShardId};
use kiseki_control::shard_topology::max_concurrent_splits;
use kiseki_log::shard::ShardState;
use kiseki_log::{LogOps, RaftShardStore};
use kiseki_proto::v1 as pb;
use prometheus::{IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry};

use crate::cluster_control::by_itself::{ByItself, Merging};
use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::state_machine::Topology;
use crate::cluster_control::{ControlCommand, ControlResponse, OpenRaftControlStore};
use decide::{Cluster, Found, Held, Of, OfNamespace, Why};
use merges::Against;
use quiet::{Pair, Quiet};
use rate::{Rate, Takes};
use room::{OfPair, Question, Room, Says};
use waits::{Seen, Waits};

/// How long the parts of it take.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    /// How often the logs are looked at.
    look: Duration,
    /// How often it is decided.
    decide: Duration,
    /// Over how long the writes are averaged.
    window: Duration,
    /// A leader decides nothing before it has led for so long.
    settle: Duration,
    /// A reservation that is older holds up no other split.
    stuck: Duration,
    /// So long a node that is no voter of the shard can be silent and hold it back.
    silent: Duration,
    /// How many splits and merges there may be at a time, by the number of nodes.
    at_once: fn(u32) -> u32,
    /// The nodes are asked about so many pairs at once. How far a shard has come costs its leader
    /// a round of its own, and in a cluster with many quiet shards all of them can be held back.
    pairs: usize,
    /// By how much waits are shorter, and limits smaller, than they are said to be.
    faster: u32,
    smaller: u64,
}

impl Pace {
    /// The real one.
    fn usual() -> Self {
        let minutes = |n: u64| Duration::from_secs(n * 60);
        Self {
            look: Duration::from_secs(10),
            decide: minutes(1),
            window: minutes(10),
            settle: minutes(10),
            stuck: minutes(10),
            silent: minutes(60),
            at_once: max_concurrent_splits,
            pairs: 16,
            faster: 1,
            smaller: 1,
        }
    }

    /// For the scenarios, which have neither the time nor a million objects: `faster` times as
    /// fast, and with limits that are `smaller` times smaller.
    fn scaled(faster: u32, smaller: u64) -> Self {
        let usual = Self::usual();
        let faster = faster.max(1);
        Self {
            look: usual.look / faster,
            decide: usual.decide / faster,
            window: usual.window / faster,
            settle: usual.settle / faster,
            stuck: usual.stuck / faster,
            silent: usual.silent / faster,
            at_once: usual.at_once,
            pairs: usual.pairs,
            faster,
            smaller,
        }
    }

    /// What a node remembers of quiet neighbours.
    pub(crate) fn quiet(&self) -> Arc<std::sync::Mutex<Quiet>> {
        let hour = Duration::from_secs(3600) / self.faster;
        Arc::new(std::sync::Mutex::new(Quiet::new(self.decide * 3, hour)))
    }

    /// By how much it is faster than the real one.
    pub(crate) fn faster(&self) -> u32 {
        self.faster
    }

    /// `KISEKI_TEST_SHARDS_BY_ITSELF=<faster>,<smaller>` counts only with the test knobs, which
    /// no production profile allows.
    pub(crate) fn from_env() -> Self {
        let set = std::env::var("KISEKI_TEST_SHARDS_BY_ITSELF").ok();
        let set = set.filter(|_| crate::web::api::test_knobs_enabled());
        let scaled = set.as_deref().and_then(|set| {
            let (faster, smaller) = set.split_once(',')?;
            Some(Self::scaled(faster.parse().ok()?, smaller.parse().ok()?))
        });
        scaled.unwrap_or_else(Self::usual)
    }
}

/// `KISEKI_SHARDS_BY_ITSELF=off`: this node splits nothing by itself when it leads.
pub(crate) fn is_off_here() -> bool {
    std::env::var("KISEKI_SHARDS_BY_ITSELF").is_ok_and(|set| set.eq_ignore_ascii_case("off"))
}

/// What is told of it.
#[derive(Clone)]
pub(crate) struct Gauges {
    begun: IntCounterVec,
    held: IntGaugeVec,
    stuck: IntGauge,
    merges: IntCounter,
    not_merged: IntGaugeVec,
}

impl Gauges {
    /// # Errors
    /// A name is taken.
    pub(crate) fn register(registry: &Registry) -> Result<Self, prometheus::Error> {
        let begun = IntCounterVec::new(
            Opts::new(
                "kiseki_shard_splits_by_itself_total",
                "Splits that this node has asked for by itself, by why (reason = objects | bytes | writes | nodes).",
            ),
            &["reason"],
        )?;
        let held = IntGaugeVec::new(
            Opts::new(
                "kiseki_shards_not_split",
                "Shards that are to be split and are not, by what is against it. Only the leader of the control plane says it.",
            ),
            &["reason"],
        )?;
        let stuck = IntGauge::new(
            "kiseki_shard_splits_stuck",
            "Splits and merges that were reserved long ago and are neither made nor given up.",
        )?;
        let merges = IntCounter::new(
            "kiseki_shard_merges_by_itself_total",
            "Merges that this node has asked for by itself.",
        )?;
        let not_merged = IntGaugeVec::new(
            Opts::new(
                "kiseki_shards_not_merged",
                "Pairs of shards that have been quiet for long enough and are not merged, by what is against it (reason = deltas: not quiet only because small objects are kept out of the log). Only the leader of the control plane says it.",
            ),
            &["reason"],
        )?;
        registry.register(Box::new(merges.clone()))?;
        registry.register(Box::new(not_merged.clone()))?;
        registry.register(Box::new(begun.clone()))?;
        registry.register(Box::new(held.clone()))?;
        registry.register(Box::new(stuck.clone()))?;
        for why in Why::ALL {
            begun.with_label_values(&[why.as_str()]).inc_by(0);
        }
        let gauges = Self {
            begun,
            held,
            stuck,
            merges,
            not_merged,
        };
        gauges.nothing();
        Ok(gauges)
    }

    fn nothing(&self) {
        self.show(&HashMap::new());
        self.show_pairs(&HashMap::new(), 0);
        self.stuck.set(0);
    }

    fn show_pairs(&self, held: &HashMap<Pair, Against>, of_deltas: usize) {
        for reason in Against::ALL {
            let pairs = match reason {
                Against::Deltas => of_deltas,
                _ => held.values().filter(|by| **by == reason).count(),
            };
            let pairs = i64::try_from(pairs).unwrap_or(i64::MAX);
            let gauge = self.not_merged.with_label_values(&[reason.as_str()]);
            gauge.set(pairs);
        }
    }

    fn show(&self, held: &HashMap<ShardId, (Why, Held)>) {
        for reason in Held::ALL {
            let shards = held.values().filter(|(_, by)| *by == reason).count();
            let shards = i64::try_from(shards).unwrap_or(i64::MAX);
            self.held.with_label_values(&[reason.as_str()]).set(shards);
        }
    }
}

/// What a node needs to split shards by itself.
pub(crate) struct SplitsByItself {
    pub(crate) store: Arc<RaftShardStore>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    pub(crate) room: Room,
    pub(crate) node_id: u64,
    pub(crate) gauges: Gauges,
    pub(crate) pace: Pace,
    /// See [`is_off_here`].
    pub(crate) off: bool,
    pub(crate) unfinished: mover::Unfinished,
}

/// What it remembers.
struct Memory {
    rates: HashMap<ShardId, Rate>,
    waits: Waits,
    leads_since: Option<Instant>,
    decided: Option<Instant>,
    /// The splits and merges that are reserved, and since when this node knows.
    reserved: BTreeMap<u64, Instant>,
    /// Since when a node has not answered, and when it was asked last.
    silent: HashMap<u64, (Instant, Instant)>,
    /// What was said last of each shard that is not split.
    held: HashMap<ShardId, (Why, Held)>,
    /// When all pairs of neighbours were looked at, and how many of them are not quiet only since
    /// small objects are kept out of their logs.
    pairs: Option<Instant>,
    of_deltas: usize,
}

impl Memory {
    fn new(map: &Topology, faster: u32) -> Self {
        Self {
            rates: HashMap::new(),
            waits: Waits::new(seen(map), faster),
            leads_since: None,
            decided: None,
            reserved: BTreeMap::new(),
            silent: HashMap::new(),
            held: HashMap::new(),
            pairs: None,
            of_deltas: 0,
        }
    }
}

impl SplitsByItself {
    pub(crate) async fn run(self) {
        let mut memory = Memory::new(&self.control.state().topology().await, self.pace.faster);
        let mut tick = tokio::time::interval(self.pace.look);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let map = self.control.state().topology().await;
            self.look(&mut memory, &map).await;
            self.look_for_breaks(&map);
            let is_due = |at: Instant| at.elapsed() >= self.pace.decide;
            if memory.pairs.is_none_or(is_due) {
                memory.pairs = Some(Instant::now());
                memory.of_deltas = self.look_at_pairs(&memory, &map).await;
            }
            let leads = self.registry.leads().await.is_ok();
            if self.is_due(&mut memory, leads, Instant::now()) {
                self.decide(&mut memory, &map).await;
            }
        }
    }

    /// Whether it is this node's to decide, and time for it.
    fn is_due(&self, memory: &mut Memory, leads: bool, now: Instant) -> bool {
        if !leads {
            memory.leads_since = None;
            memory.held.clear();
            memory.silent.clear();
            self.gauges.nothing();
            return false;
        }
        let since = *memory.leads_since.get_or_insert(now);
        let rested = memory.decided.map(|at| now.duration_since(at));
        let is_due = now.duration_since(since) >= self.pace.settle
            && rested.is_none_or(|rested| rested >= self.pace.decide);
        if is_due {
            memory.decided = Some(now);
        }
        is_due
    }

    /// What every node keeps, whether it leads or not.
    async fn look(&self, memory: &mut Memory, map: &Topology) {
        let now = Instant::now();
        let ceiling = map.by_itself.limits().writes / self.pace.smaller.max(1);
        let hosted: HashSet<ShardId> = self.store.shard_ids().into_iter().collect();
        memory.rates.retain(|shard, _| hosted.contains(shard));
        for shard in hosted {
            let Some(taken) = self.store.taken_in(shard).await else {
                continue;
            };
            let sizes = self.takes(shard).await;
            let rate = memory.rates.entry(shard);
            let rate = rate.or_insert_with(|| Rate::new(now, taken, sizes));
            rate.look(now, taken, sizes, ceiling, self.pace.window);
        }
        memory.waits.look(seen(map), now);
        let reserved = map.splits.iter().map(|p| p.number);
        let reserved: BTreeSet<u64> = reserved
            .chain(map.merges.iter().map(|p| p.number))
            .collect();
        memory
            .reserved
            .retain(|number, _| reserved.contains(number));
        for number in reserved {
            memory.reserved.entry(number).or_insert(now);
        }
    }

    /// Which objects go into the shard's log now (`I-SF1`, `I-SF2`, `I-SF7`).
    async fn takes(&self, shard: ShardId) -> Takes {
        let says = self.store.inline_now(shard).await;
        let floor = kiseki_log::shard::ShardConfig::default().inline_floor_bytes;
        match says.map(|says| says.threshold) {
            Some(threshold) if threshold <= floor => Takes::Least,
            Some(threshold) if threshold < rate::highest() => Takes::Less,
            _ => Takes::All,
        }
    }

    async fn decide(&self, memory: &mut Memory, map: &Topology) {
        let stuck = memory
            .reserved
            .values()
            .filter(|since| self.is_stuck(since));
        let stuck = stuck.count();
        self.gauges
            .stuck
            .set(i64::try_from(stuck).unwrap_or(i64::MAX));
        if stuck > 0 {
            tracing::warn!(
                splits = stuck,
                "splits or merges were reserved long ago and are neither made nor given up: do their shards have a majority?"
            );
        }
        if self.off || !map.by_itself.is_on() {
            memory.held.clear();
            self.gauges.nothing();
            return;
        }
        let found = self.find(memory, map).await;
        let free = found.into_iter().filter(|(_, f)| f.held.is_none());
        let asked: HashSet<NamespaceId> = free.map(|(namespace, _)| namespace).collect();
        let says = if asked.is_empty() {
            BTreeMap::new()
        } else {
            self.ask(asked.iter().copied().collect(), map, &mut memory.silent)
                .await
        };
        let said = Said { asked, says };
        let mut tried = HashSet::new();
        let held = loop {
            let moment = self.moment(memory, &said).await;
            let next = moment.free.iter().find(|next| !tried.contains(&next.shard));
            let Some(next) = next else {
                break moment.held;
            };
            tried.insert(next.shard);
            if !self.split(next, memory, &said).await {
                break moment.held;
            }
        };
        for (shard, what) in &held {
            if memory.held.get(shard) != Some(what) {
                let (why, by) = (what.0.as_str(), what.1.as_str());
                tracing::warn!(shard_id = %shard.0, why, held_back_by = by, "a shard is to be split and is not");
            }
        }
        self.gauges.show(&held);
        memory.held = held;
        if tried.is_empty() {
            self.merge(memory).await;
        }
    }

    fn is_stuck(&self, since: &Instant) -> bool {
        since.elapsed() >= self.pace.stuck
    }

    /// What may be split now, and what may not, going by the map and the switch of this moment
    /// and by what the nodes have `said`. To ask them takes time, to put a request on record too,
    /// and each split changes how many shards there are.
    async fn moment(&self, memory: &mut Memory, said: &Said) -> Moment {
        let map = self.control.state().topology().await;
        // A split that has ended since the last look is one to wait after.
        memory.waits.look(seen(&map), Instant::now());
        let mut moment = Moment::default();
        if !map.by_itself.is_on() {
            return moment;
        }
        for (namespace, found) in self.find(memory, &map).await {
            let Found { shard, why, held } = found;
            // What has come up since then is asked about the next time.
            if held.is_none() && !said.asked.contains(&namespace) {
                continue;
            }
            let voters = self.voters(shard);
            let leader = Self::may(&voters, &map);
            let held = held
                .or_else(|| leader.err())
                .or_else(|| self.unfinished.has(shard).then_some(Held::Votes))
                .or_else(|| self.agree(namespace, &said.says, &voters, memory));
            if let Some(held) = held {
                moment.held.insert(shard, (why, held));
                continue;
            }
            let record = map.namespaces.iter().find_map(|(id, _, shards)| {
                let record = shards.iter().find(|s| s.shard_id == shard)?;
                Some((id.clone(), record.midpoint()?))
            });
            if let (Some((namespace_id, midpoint)), Ok(leader)) = (record, leader) {
                moment.free.push(Free {
                    shard,
                    why,
                    namespace_id,
                    midpoint,
                    leader,
                    voters: voters.all,
                });
            }
        }
        let splits = map.splits.iter().map(|p| p.number);
        let mut reserved: Vec<u64> = splits.chain(map.merges.iter().map(|p| p.number)).collect();
        reserved.retain(|number| {
            let since = memory.reserved.get(number);
            since.is_none_or(|since| !self.is_stuck(since))
        });
        if reserved.len() >= (self.pace.at_once)(self.nodes(&map)) as usize {
            moment.free.clear();
        }
        moment
    }

    /// The nodes that take shards: neither evicted nor draining.
    fn nodes(&self, map: &Topology) -> u32 {
        let voters = self.control.voters().into_iter().map(|(id, _)| NodeId(id));
        let there = voters.filter(|n| !map.evicted.contains(n) && !map.draining.contains(n));
        u32::try_from(there.count()).unwrap_or(u32::MAX)
    }

    /// What there is to split, and in which namespace: what is at a ceiling comes first.
    async fn find(&self, memory: &Memory, map: &Topology) -> Vec<(NamespaceId, Found)> {
        let shards = Shards::of(map);
        let cluster = Cluster {
            limits: map.by_itself.limits(),
            nodes: self.nodes(map),
            shards: shards.all,
            smaller: self.pace.smaller,
        };
        let mut all = Vec::new();
        for (id, tenant, records) in &map.namespaces {
            let Ok(id) = uuid::Uuid::parse_str(id) else {
                continue;
            };
            let namespace = NamespaceId(id);
            if namespace == NamespaceId::AUDIT_SEGMENTS {
                // Nobody has looked at what the retirement of segments does with more shards.
                continue;
            }
            let counts = match self.room.compositions.counts(namespace) {
                Ok(counts) => counts,
                Err(e) => {
                    tracing::warn!(namespace = %id, error = %e, "how much a namespace has is not known: it is not split now");
                    continue;
                }
            };
            let mut of = OfNamespace {
                shards: Vec::with_capacity(records.len()),
                objects: counts.rows(),
                bytes: counts.small(),
                of_tenant: shards.of_tenant.get(tenant).copied().unwrap_or(0),
            };
            for record in records {
                of.shards.push(self.of(record, memory, &shards).await);
            }
            let found = decide::find(&of, &cluster);
            all.extend(found.into_iter().map(|found| (namespace, found)));
        }
        all.sort_by_key(|(_, found)| found.why == Why::Nodes);
        all
    }

    async fn of(
        &self,
        record: &crate::cluster_control::state_machine::ShardSnapshot,
        memory: &Memory,
        shards: &Shards,
    ) -> Of {
        let shard = record.shard_id;
        let state = LogOps::shard_health(&*self.store, shard).await;
        let rate = memory.rates.get(&shard);
        // Its log begins nothing meanwhile (ADR-034 §2b), so a split would be given up.
        let counts = self.store.counts(shard).await;
        let takes_counts = counts.is_ok_and(|counts| counts.taking().is_some());
        Of {
            shard,
            keys: decide::keys(&record.range_start, &record.range_end),
            writes: rate.and_then(|rate| rate.per_second(self.pace.window)),
            is_busy: shards.busy.contains(&shard) || takes_counts,
            is_split: shards.split.contains(&shard),
            in_maintenance: self.store.maintenance().now().has(shard)
                || state.is_ok_and(|info| info.state == ShardState::Maintenance),
            waits: memory.waits.waits(shard, Instant::now()),
        }
    }

    fn voters(&self, shard: ShardId) -> Voters {
        let view = self.store.membership_view(shard);
        Voters {
            leader: self.store.shard_leader(shard),
            all: view.map_or_else(Vec::new, |view| view.voters.into_iter().collect()),
        }
    }

    /// The leader of the shard, if its voters can make a split.
    fn may(voters: &Voters, map: &Topology) -> Result<u64, Held> {
        let leader = voters.leader.filter(|leader| voters.all.contains(leader));
        let leader = leader.ok_or(Held::NoLeader)?;
        let leaves = |n: &u64| {
            let node = NodeId(*n);
            map.draining.contains(&node) || map.evicted.contains(&node)
        };
        if voters.all.iter().any(leaves) {
            return Err(Held::Drains);
        }
        Ok(leader)
    }

    /// Ask every node that is not evicted, this one too. `None`: it does not answer.
    async fn ask(
        &self,
        namespaces: Vec<NamespaceId>,
        map: &Topology,
        silent: &mut HashMap<u64, (Instant, Instant)>,
    ) -> BTreeMap<u64, Answer> {
        let others = self.registry.other_nodes();
        let others = others.filter(|n| !map.evicted.contains(&NodeId(*n)));
        let question = Question {
            namespaces,
            ..Question::default()
        };
        let asked = others.map(|node| {
            let question = &question;
            async move { (node, ask(&self.registry, node, question).await) }
        });
        let mut says: BTreeMap<u64, Answer> =
            futures::future::join_all(asked).await.into_iter().collect();
        says.insert(self.node_id, self.room.answer(question).await);
        let now = Instant::now();
        // Nobody is asked while there is nothing to split.
        silent.retain(|_, (_, last)| now.duration_since(*last) < self.pace.stuck);
        for (node, answer) in &says {
            if *answer == Answer::Silent {
                silent.entry(*node).or_insert((now, now)).1 = now;
            } else {
                silent.remove(node);
            }
        }
        let has_room = |a: &Answer| matches!(a, Answer::Says(says) if says.room);
        let against: Vec<_> = says.iter().filter(|(_, a)| !has_room(a)).collect();
        if !against.is_empty() {
            tracing::warn!(nodes = ?against, "shards are to be split, and these nodes have no room for one more, are of an older version, or do not answer");
        }
        says
    }

    /// What the nodes have against a split of a shard of `namespace` with these voters.
    fn agree(
        &self,
        namespace: NamespaceId,
        says: &BTreeMap<u64, Answer>,
        voters: &Voters,
        memory: &Memory,
    ) -> Option<Held> {
        let as_files =
            |a: &Answer| matches!(a, Answer::Says(says) if says.as_files.contains(&namespace));
        if says.values().any(as_files) {
            return Some(Held::Files);
        }
        let is_against = says.iter().any(|(node, answer)| match answer {
            Answer::Says(says) => !says.room,
            Answer::IsOlder => true,
            Answer::Silent => {
                let since = memory.silent.get(node);
                voters.all.contains(node)
                    || since.is_none_or(|(since, _)| since.elapsed() < self.pace.silent)
            }
        });
        is_against.then_some(Held::Node)
    }

    /// Reserve the split. The request is on record first (`I-A7`); the outcome is the split
    /// driver's to record, if there is something to split then. Returns whether another one may be
    /// asked for in this round.
    async fn split(&self, next: &Free, memory: &mut Memory, said: &Said) -> bool {
        let shard = next.shard;
        let new = ShardId(uuid::Uuid::new_v4());
        let what = audit_text!["split of shard ", shard, " into ", new];
        let asks = ": requested by the cluster itself, because of its ";
        let asks = audit_text![what.clone(), asks, next.why.as_str()];
        if let Err(e) = self.record(asks).await {
            tracing::warn!(shard_id = %shard.0, error = %e, "a shard is not split: the audit log does not take the request");
            // Nor would it take the next one.
            return false;
        }
        if !self.moment(memory, said).await.free.contains(next) {
            let ends = ": not asked for, as things have changed since";
            self.record_the_end(audit_text![what, ends]).await;
            return true;
        }
        let done = self.control.submit(next.command(new)).await;
        self.asked(next, new, what, done, &mut memory.waits).await
    }

    /// The control plane has answered the request.
    async fn asked(
        &self,
        next: &Free,
        new: ShardId,
        what: AuditText,
        done: Result<ControlResponse, std::io::Error>,
        waits: &mut Waits,
    ) -> bool {
        let (shard, why) = (next.shard, next.why.as_str());
        let (ends, goes_on) = match done {
            Ok(ControlResponse::SplitPrepared { number }) => {
                waits.asked(new, shard);
                self.gauges.begun.with_label_values(&[why]).inc();
                tracing::info!(shard_id = %shard.0, new = %new.0, number, why, "a shard is split by itself");
                return true;
            }
            Ok(refused) => {
                tracing::warn!(shard_id = %shard.0, ?refused, "a shard is not split");
                (": refused by the control plane", true)
            }
            // Then nothing was written (see `submit`).
            Err(e) if e.to_string().contains("forward request to") => {
                tracing::warn!(shard_id = %shard.0, error = %e, "a shard is not split: another node leads the control plane now");
                (
                    ": not asked for, as this node does not lead any more",
                    false,
                )
            }
            Err(e) => {
                tracing::warn!(shard_id = %shard.0, error = %e, "whether a shard is split is not known");
                waits.asked(new, shard);
                return false;
            }
        };
        // There never was such a split, so there is nothing to wait after.
        self.record_the_end(audit_text![what, ends]).await;
        goes_on
    }

    async fn record(&self, what: AuditText) -> Result<(), kiseki_audit::error::AuditError> {
        let event = crate::drain_driver::node_lifecycle_event(self.node_id, "control-plane", what);
        self.audit.append_committed(event).await
    }

    async fn record_the_end(&self, what: AuditText) {
        if let Err(e) = self.record(what).await {
            tracing::warn!(error = %e, "that a shard was not split after all is not on record");
        }
    }
}

/// What the nodes have said in this round, and about which namespaces they were asked.
struct Said {
    asked: HashSet<NamespaceId>,
    says: BTreeMap<u64, Answer>,
}

/// See [`SplitsByItself::moment`].
#[derive(Default)]
struct Moment {
    held: HashMap<ShardId, (Why, Held)>,
    /// What may be split. Empty if as many are on their way as there may be.
    free: Vec<Free>,
}

/// A shard that may be split, and how.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Free {
    shard: ShardId,
    why: Why,
    namespace_id: String,
    midpoint: [u8; 32],
    leader: u64,
    voters: Vec<u64>,
}

impl Free {
    fn command(&self, new: ShardId) -> ControlCommand {
        ControlCommand::PrepareSplit {
            namespace_id: self.namespace_id.clone(),
            source_shard_id: self.shard,
            new_shard_id: new,
            midpoint: self.midpoint,
            new_leader: NodeId(self.leader),
            new_members: self.voters.iter().copied().map(NodeId).collect(),
        }
    }
}

/// What a node says when it is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Says(Says),
    /// It does not know the question.
    IsOlder,
    Silent,
}

/// Ask another node.
pub(crate) async fn ask(registry: &ControlRaftRegistry, node: u64, asked: &Question) -> Answer {
    let answer = tokio::time::timeout(asked.answer_within(), ask_one(registry, node, asked));
    answer.await.unwrap_or(Answer::Silent)
}

async fn ask_one(registry: &ControlRaftRegistry, node: u64, asked: &Question) -> Answer {
    let namespaces = asked.namespaces.iter();
    let ask = pb::RoomForAShardRequest {
        namespace_ids: namespaces.map(|n| n.0.as_bytes().to_vec()).collect(),
        pairs: asked.pairs.iter().map(|pair| pair.to_proto()).collect(),
        shards: asked.shards,
        only_votes: asked.only_votes,
    };
    let answer = match registry.connect(node).await {
        Ok(mut there) => there.room_for_a_shard(ask).await,
        Err(e) => Err(e),
    };
    match answer {
        Ok(says) => Answer::of(says.into_inner(), asked),
        Err(e) if e.code() == tonic::Code::Unimplemented => Answer::IsOlder,
        Err(e) => {
            tracing::debug!(
                node,
                error = e.message(),
                "a node does not say whether it has room"
            );
            Answer::Silent
        }
    }
}

impl Answer {
    fn of(says: pb::RoomForAShardResponse, asked: &Question) -> Self {
        // It has room for one, and nobody knows whether for all.
        if says.shards != asked.shards {
            return Self::IsOlder;
        }
        let ids = says.used_as_files.iter();
        let ids = ids.map(|id| uuid::Uuid::from_slice(id).map(NamespaceId));
        match ids.collect() {
            Ok(as_files) => Self::Says(Says {
                room: says.room,
                as_files,
                votes: moves::OfVotes::from_proto(says.disk(), says.moves_votes),
                pairs: says.pairs.into_iter().map(OfPair::from_proto).collect(),
            }),
            Err(_) => Self::Silent,
        }
    }
}

/// Why a tenant's admin gets no bucket with several shards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Full {
    Tenant { has: usize, most: usize },
    Cluster { has: usize, most: usize },
}

/// How many shards there may be after a tenant's admin has made some (ADR-033 §1a).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Most {
    pub(crate) of_tenant: usize,
    pub(crate) of_cluster: usize,
}

impl Default for Most {
    /// The last quarter of what a cluster takes is for splits: otherwise two tenants could take all
    /// of it.
    fn default() -> Self {
        Self {
            of_tenant: decide::OF_TENANT,
            of_cluster: decide::OF_CLUSTER / 4 * 3,
        }
    }
}

/// Whether a tenant's admin may make `more` shards.
pub(crate) fn takes_more(map: &Topology, tenant: OrgId, more: u32, most: Most) -> Result<(), Full> {
    let (shards, more) = (Shards::of(map), more as usize);
    let has = shards.of_tenant.get(&tenant).copied().unwrap_or(0);
    let (of_cluster, most) = (most.of_cluster, most.of_tenant);
    if has.saturating_add(more) > most {
        return Err(Full::Tenant { has, most });
    }
    let (has, most) = (shards.all, of_cluster);
    if has.saturating_add(more) > most {
        return Err(Full::Cluster { has, most });
    }
    Ok(())
}

/// Who votes in a shard, and leads it.
struct Voters {
    leader: Option<u64>,
    all: Vec<u64>,
}

/// How many shards there are, also those that a merge has left open.
struct Shards {
    /// No tenant counts for more than [`decide::OF_TENANT`]: splits at a ceiling have no such
    /// limit, and those of one tenant must not take all the room there is for the others.
    all: usize,
    of_tenant: HashMap<OrgId, usize>,
    /// Those of a split or merge that is reserved.
    busy: HashSet<ShardId>,
    /// Those of a split.
    split: HashSet<ShardId>,
}

impl Shards {
    fn of(map: &Topology) -> Self {
        let mut tenants = HashMap::new();
        let (mut of_none, mut of_tenant) = (0, HashMap::<_, usize>::new());
        for (id, tenant, shards) in &map.namespaces {
            tenants.insert(id.as_str(), *tenant);
            *of_tenant.entry(*tenant).or_default() += shards.len();
        }
        let more = map.merged_in.iter().map(String::as_str);
        for id in more.chain(map.splits.iter().map(|p| p.namespace_id.as_str())) {
            if let Some(tenant) = tenants.get(id) {
                *of_tenant.entry(*tenant).or_default() += 1;
            } else {
                of_none += 1;
            }
        }
        let split: HashSet<ShardId> = map.splits.iter().map(|p| p.source).collect();
        let merged = map.merges.iter().flat_map(|p| [p.lower, p.upper]);
        let busy = split.iter().copied().chain(merged).collect();
        let counted = of_tenant
            .values()
            .map(|shards| *shards.min(&decide::OF_TENANT));
        Self {
            all: of_none + counted.sum::<usize>(),
            of_tenant,
            busy,
            split,
        }
    }
}

fn seen(map: &Topology) -> Seen {
    let shards = map.namespaces.iter().flat_map(|(_, _, shards)| shards);
    Seen {
        mapped: shards.map(|s| (s.shard_id, s.split_from)).collect(),
        reserved: map.splits.iter().map(|p| (p.new.0, p.source)).collect(),
    }
}

/// Reads and changes what is set, for a cluster admin.
#[derive(Clone)]
pub(crate) struct Settings {
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
}

impl Settings {
    pub(crate) async fn get(&self) -> Result<(ByItself, Merging), tonic::Status> {
        let within = crate::cluster_control::current::CATCH_UP_WAIT;
        let caught_up = self.control.catch_up(within).await;
        caught_up.map_err(|e| tonic::Status::unavailable(e.to_string()))?;
        let set = self.control.state().topology().await;
        Ok((set.by_itself, set.merging))
    }

    pub(crate) async fn set(
        &self,
        change: crate::cluster_control::by_itself::Change,
    ) -> Result<(), tonic::Status> {
        let cmd = ControlCommand::SetSplitsByItself { change };
        self.registry.at_leader("SetSplitsByItself", cmd).await
    }

    pub(crate) async fn set_merging(
        &self,
        below_pct: Option<u8>,
        after_hours: Option<u16>,
    ) -> Result<(), tonic::Status> {
        let cmd = ControlCommand::SetMergesByItself {
            below_pct,
            after_hours,
        };
        self.registry.at_leader("SetMergesByItself", cmd).await
    }
}

#[cfg(test)]
mod merges_tests;
#[cfg(test)]
pub(crate) mod tests;
