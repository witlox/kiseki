//! Merges that begin by themselves (`I-L13`, `I-L11`, `I-O6`; ADR-034 §4a).
//!
//! Nothing about a merge is urgent, and for a while it is a burden for two shards. So where a
//! split goes ahead with a doubt, a merge waits.

use kiseki_common::ids::SequenceNumber;
use kiseki_control::shard_topology::ShardTopologyConfig;
use kiseki_log::raft::MembershipView;

use super::quiet::{is_quiet, Ceilings, One, Pair};
use super::{
    audit_text, decide, Answer, AskedPair, AuditText, BTreeMap, BTreeSet, ControlCommand,
    ControlResponse, Duration, HashMap, Held, Instant, Memory, NamespaceId, NodeId, ShardId,
    Shards, SplitsByItself, Topology,
};
use crate::cluster_control::merges::leaves_enough;
use crate::cluster_control::state_machine::ShardSnapshot;

/// The lower shard has no more rows, and no more living rows of chunks: the first stop the reads of
/// its keys for as long as they take to change hands, and while the others do no reference that it
/// has counted can be given up (measured, ADR-033 §3b).
const LARGE: u64 = 100_000;

/// So long a node may take to answer. Its hydrators have two seconds of it.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// So long the leader of a shard may take to say how far it has come.
const LEADER_WITHIN: Duration = Duration::from_secs(2);

const HOUR: Duration = Duration::from_secs(3600);

/// A namespace rests after a split for as many times as long as a pair has to be quiet, and at
/// least for so long. A pair of which nothing comes for as long is told.
const TIMES: u32 = 7;
const AT_LEAST: Duration = Duration::from_secs(3 * 24 * 3600);

/// Why a pair that is due is not merged all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Against {
    /// Another merge or split is on its way.
    Another,
    /// The log of a shard that was merged is still open.
    Open,
    TooLarge,
    /// Renames would work afterwards, and fail again after the next split.
    Files,
    /// A voter drains.
    Drains,
    /// One of the two has no leader, or it does not say how far it has come.
    NoLeader,
    /// The node that leads one of the two has not seen it quiet for as long.
    Leader,
    /// A node has no room, does not follow the logs, is of an older version, or does not answer.
    Node,
    /// The nodes were never asked about it: others come first.
    Turn,
    /// The control plane refused it less than an hour ago.
    Refused,
    /// The audit log does not take the request.
    Audit,
    /// Not due: it would be quiet if small objects were not kept out of its log now.
    Deltas,
}

/// The nodes that have no room, do not follow the logs of the pair that was asked about as number
/// `n`, are of an older version, or do not answer.
fn disagree(n: usize, says: &BTreeMap<u64, Answer>) -> Vec<u64> {
    let agrees = |answer: &Answer| match answer {
        Answer::Says(says) => says.room && says.pairs.get(n).is_some_and(|of| of.follows),
        Answer::IsOlder | Answer::Silent => false,
    };
    let against = says.iter().filter(|(_, answer)| !agrees(answer));
    against.map(|(node, _)| *node).collect()
}

/// Everybody whom the closing of a merged shard will ask: the nodes that are `known`, and who has
/// a replica of the two shards.
pub(super) fn who_is_asked(
    known: impl Iterator<Item = u64>,
    views: impl Iterator<Item = MembershipView>,
    map: &Topology,
) -> BTreeSet<u64> {
    let mut nodes: BTreeSet<u64> = known.collect();
    for view in views {
        nodes.extend(view.voters.iter().chain(&view.learners));
    }
    nodes.retain(|n| !map.evicted.contains(&NodeId(*n)));
    nodes
}

impl Against {
    pub(super) const ALL: [Self; 12] = [
        Self::Another,
        Self::Open,
        Self::TooLarge,
        Self::Files,
        Self::Drains,
        Self::NoLeader,
        Self::Leader,
        Self::Node,
        Self::Turn,
        Self::Refused,
        Self::Audit,
        Self::Deltas,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Another => "another",
            Self::Open => "not_closed",
            Self::TooLarge => "too_large",
            Self::Files => "file_system",
            Self::Drains => "voter_drains",
            Self::NoLeader => "no_leader",
            Self::Leader => "leader",
            Self::Node => "node",
            Self::Turn => "turn",
            Self::Refused => "refused",
            Self::Audit => "audit",
            Self::Deltas => "deltas",
        }
    }
}

/// A pair that is due.
#[derive(Clone, Copy, Debug)]
pub(super) struct Asked {
    pub(super) pair: Pair,
    pub(super) quiet: Duration,
    pub(super) namespace: NamespaceId,
    pub(super) is_refused: bool,
    pub(super) last: Option<Against>,
}

impl SplitsByItself {
    /// How long two shards have to be quiet.
    fn after(&self, map: &Topology) -> Duration {
        HOUR * u32::from(map.merging.after_hours()) / self.pace.faster.max(1)
    }

    /// How long a namespace is left alone after a split.
    pub(super) fn rest(&self, map: &Topology) -> Duration {
        (self.after(map) * TIMES).max(AT_LEAST / self.pace.faster.max(1))
    }

    /// What breaks the time of a pair: it would be over before the next look at all pairs.
    pub(super) fn look_for_breaks(&self, map: &Topology) {
        // Where nobody may write, nothing is quiet.
        let shut = self.store.maintenance().refuses_all();
        let set = self.store.maintenance().now();
        let busy = Shards::of(map).busy;
        let breaks = |shard: ShardId| shut || set.has(shard) || busy.contains(&shard);
        self.room.quiet().forget(breaks);
        let shards = map.namespaces.iter().filter_map(|(id, _, shards)| {
            let id = NamespaceId(uuid::Uuid::parse_str(id).ok()?);
            Some(shards.iter().map(move |s| (id, s)))
        });
        let shards = shards.flatten();
        let shards = shards.map(|(id, s)| (id, s.shard_id, s.split_from.is_some()));
        self.room.quiet().see(shards, Instant::now());
    }

    /// Look at all pairs. Every node does, whether it leads or not. Returns how many are not quiet
    /// only since small objects are kept out of their logs.
    pub(super) async fn look_at_pairs(&self, memory: &Memory, map: &Topology) -> usize {
        self.look_for_breaks(map);
        // Such a one is not closed when it is empty (ADR-034 §2b).
        let owned = self.room.compositions.list_namespaces();
        let owned: std::collections::HashSet<ShardId> =
            owned.iter().map(|ns| ns.shard_id).collect();
        let now = Instant::now();
        let mut quiet = HashMap::new();
        let mut of_deltas = 0;
        let shut = self.store.maintenance().refuses_all();
        let shards = Shards::of(map);
        for (id, _, records) in &map.namespaces {
            let Ok(id) = uuid::Uuid::parse_str(id) else {
                continue;
            };
            let namespace = NamespaceId(id);
            let below_pct = map.merging.below_pct_in(namespace);
            if shut
                || records.len() < 2
                || below_pct == 0
                || namespace == NamespaceId::AUDIT_SEGMENTS
                || self.room.quiet().was_split(namespace, self.rest(map), now)
            {
                continue;
            }
            let ones = match self.ones(namespace, records, memory, &shards).await {
                Ok(ones) => ones,
                Err(e) => {
                    tracing::warn!(namespace = %id, error = %e, "how much a namespace has is not known: none of its shards are merged now");
                    continue;
                }
            };
            let ceilings = Ceilings::of(&map.by_itself.limits(), below_pct, self.pace.smaller);
            let there = u32::try_from(records.len()).unwrap_or(u32::MAX);
            let config = ShardTopologyConfig::default();
            let enough = leaves_enough(&config, there, map.nodes);
            for two in ones.windows(2) {
                let [(lower, of_lower), (upper, of_upper)] = two else {
                    continue;
                };
                let pair = (lower.shard, upper.shard);
                if owned.contains(&pair.0) {
                    continue;
                }
                if is_quiet(lower, upper, &ceilings, enough) {
                    quiet.insert(pair, [lower.start, upper.start, upper.end]);
                    continue;
                }
                let as_split = |one: &One, writes: &Option<u64>| One {
                    writes: *writes,
                    ..*one
                };
                let (lower, upper) = (as_split(lower, of_lower), as_split(upper, of_upper));
                of_deltas += usize::from(is_quiet(&lower, &upper, &ceilings, enough));
            }
        }
        self.room.quiet().look(&quiet, now);
        of_deltas
    }

    /// The shards of a namespace, in the order of their keys, each with what its log took in as it
    /// counts for a split.
    pub(super) async fn ones(
        &self,
        namespace: NamespaceId,
        records: &[ShardSnapshot],
        memory: &Memory,
        shards: &Shards,
    ) -> Result<Vec<(One, Option<u64>)>, String> {
        let counts = self.room.compositions.counts(namespace);
        let counts = counts.map_err(|e| e.to_string())?;
        let mut ones = Vec::with_capacity(records.len());
        for record in records {
            let of = self.of(record, memory, shards).await;
            let rate = memory.rates.get(&of.shard);
            let one = One {
                shard: of.shard,
                start: record.range_start,
                end: record.range_end,
                rows: decide::part_of(counts.rows(), of.keys),
                bytes: decide::part_of(counts.small(), of.keys),
                writes: rate.and_then(|rate| rate.at_most(self.pace.window)),
                is_busy: of.is_busy || of.in_maintenance,
            };
            ones.push((one, of.writes));
        }
        ones.sort_by_key(|(one, _)| one.start);
        Ok(ones)
    }

    /// The pairs that are due, by the memory of this node.
    fn due(&self, map: &Topology) -> Vec<Asked> {
        let due = self.room.quiet().due(self.after(map), Instant::now());
        let due = due.into_iter().filter_map(|due| {
            let of = map.namespaces.iter().find(|(_, _, shards)| {
                let has = |shard| shards.iter().any(|s| s.shard_id == shard);
                has(due.pair.0) && has(due.pair.1)
            })?;
            Some(Asked {
                pair: due.pair,
                quiet: due.quiet,
                is_refused: due.is_refused,
                last: due.last,
                namespace: NamespaceId(uuid::Uuid::parse_str(&of.0).ok()?),
            })
        });
        due.collect()
    }

    /// Begin one merge at most. Nothing is to be split now.
    pub(super) async fn merge(&self, memory: &mut Memory) {
        let map = self.control.state().topology().await;
        let due = self.due(&map);
        let mut held = HashMap::new();
        let mut free = Vec::new();
        // Of those that the nodes are not asked about now, what was said before counts.
        let mut told = Vec::new();
        let all = self.what_stops_all(&map).await;
        for asked in &due {
            let held_here = async { self.held_here(asked, &map).await };
            let why = match all {
                None if asked.is_refused => Some(Against::Refused),
                None if free.len() >= self.pace.pairs => {
                    held.insert(asked.pair, asked.last.unwrap_or(Against::Turn));
                    continue;
                }
                None => held_here.await,
                why => why,
            };
            told.push(*asked);
            if let Some(why) = why {
                held.insert(asked.pair, why);
            } else {
                free.push(*asked);
            }
        }
        let questions = self.questions(&free, &map).await;
        for (asked, question) in free.iter().zip(&questions) {
            if question.is_none() {
                held.insert(asked.pair, Against::NoLeader);
                self.was_asked_about(asked.pair, Against::NoLeader);
            }
        }
        let asked = free.into_iter().zip(questions);
        let asked: Vec<_> = asked.filter_map(|(a, q)| Some((a, q?))).collect();
        let says = if asked.is_empty() {
            BTreeMap::new()
        } else {
            self.ask_about(&asked, &map).await
        };
        let mut next = None;
        let mut against = HashMap::new();
        for (n, (one, _)) in asked.iter().enumerate() {
            against.insert(one.pair, disagree(n, &says));
            if let Some(why) = self.agree_to(n, one, &says) {
                held.insert(one.pair, why);
                self.was_asked_about(one.pair, why);
            } else {
                next = next.or(Some(*one));
            }
        }
        self.tell(&told, &held, &against, &map);
        self.gauges.show_pairs(&held, memory.of_deltas);
        if let Some(next) = next {
            if let Some(why) = self.begin(next, memory).await {
                held.insert(next.pair, why);
                self.gauges.show_pairs(&held, memory.of_deltas);
            }
        }
    }

    fn was_asked_about(&self, pair: Pair, why: Against) {
        self.room.quiet().was_asked_about(pair, why, Instant::now());
    }

    /// What holds every pair back.
    pub(super) async fn what_stops_all(&self, map: &Topology) -> Option<Against> {
        if !map.splits.is_empty() || !map.merges.is_empty() {
            return Some(Against::Another);
        }
        if !map.merged_in.is_empty() {
            return Some(Against::Open);
        }
        for record in map.namespaces.iter().flat_map(|(_, _, shards)| shards) {
            // One that does not say so counts as if it did.
            let counts = self.store.counts(record.shard_id).await;
            if !counts.is_ok_and(|counts| counts.taking().is_none()) {
                return Some(Against::Another);
            }
        }
        None
    }

    /// What is against it that this node can tell by itself.
    pub(super) async fn held_here(&self, asked: &Asked, map: &Topology) -> Option<Against> {
        let (lower, upper) = asked.pair;
        let as_files = self.room.compositions.used_as_files(asked.namespace);
        if as_files.unwrap_or(true) {
            return Some(Against::Files);
        }
        for shard in [lower, upper] {
            match Self::may(&self.voters(shard), map) {
                Ok(_) => {}
                Err(Held::Drains) => return Some(Against::Drains),
                Err(_) => return Some(Against::NoLeader),
            }
        }
        let mut records = map.namespaces.iter().flat_map(|(_, _, shards)| shards);
        let Some(record) = records.find(|s| s.shard_id == lower) else {
            return Some(Against::Another);
        };
        let keys = decide::keys(&record.range_start, &record.range_end);
        let counts = self.room.compositions.counts(asked.namespace).ok();
        let rows = counts.map(|counts| decide::part_of(counts.rows(), keys));
        let large = LARGE / self.pace.smaller.max(1);
        if rows.is_none_or(|rows| rows > large) {
            return Some(Against::TooLarge);
        }
        let most = usize::try_from(large).unwrap_or(usize::MAX);
        let more = most.saturating_add(1);
        let of_chunks = self.store.living_chunk_rows(lower, more).await;
        (of_chunks.is_none_or(|rows| rows > most)).then_some(Against::TooLarge)
    }

    /// What the nodes are asked about each pair. `None`: a leader does not say how far it is.
    pub(super) async fn questions(&self, free: &[Asked], map: &Topology) -> Vec<Option<AskedPair>> {
        let quiet = self.after(map);
        // A shard can be in two of the pairs.
        let shards: std::collections::HashSet<ShardId> =
            free.iter().flat_map(|a| [a.pair.0, a.pair.1]).collect();
        let upto = shards.into_iter().map(|shard| async move {
            let upto = self.store.posix_read_barrier(shard);
            let upto = tokio::time::timeout(LEADER_WITHIN, upto).await.ok()?;
            Some((shard, upto.ok()?))
        });
        let upto = futures::future::join_all(upto).await;
        let upto: HashMap<ShardId, SequenceNumber> = upto.into_iter().flatten().collect();
        let asked = free.iter().map(|asked| {
            let (lower, upper) = asked.pair;
            Some(AskedPair {
                pair: asked.pair,
                upto: (*upto.get(&lower)?, *upto.get(&upper)?),
                quiet,
            })
        });
        asked.collect()
    }

    /// Ask everybody whom the closing of the lower shard will ask, in one question.
    async fn ask_about(
        &self,
        asked: &[(Asked, AskedPair)],
        map: &Topology,
    ) -> BTreeMap<u64, Answer> {
        let shards = asked.iter().flat_map(|(a, _)| [a.pair.0, a.pair.1]);
        let views = shards.filter_map(|shard| self.store.membership_view(shard));
        let voters = self.control.voters().into_iter().map(|(id, _)| id);
        let mut nodes = who_is_asked(self.registry.other_nodes().chain(voters), views, map);
        nodes.remove(&self.node_id);
        let namespaces: BTreeSet<uuid::Uuid> = asked.iter().map(|(a, _)| a.namespace.0).collect();
        let namespaces: Vec<_> = namespaces.into_iter().map(NamespaceId).collect();
        let pairs: Vec<AskedPair> = asked.iter().map(|(_, question)| *question).collect();
        let (of, pairs) = (&namespaces, &pairs);
        let others = nodes.into_iter().map(|node| async move {
            let answer = tokio::time::timeout(ANSWER_WITHIN, self.ask_one(node, of, pairs));
            (node, answer.await.unwrap_or(Answer::Silent))
        });
        let here = async {
            let says = self.room.says(namespaces.clone(), pairs.clone());
            let says = tokio::time::timeout(ANSWER_WITHIN, says).await;
            says.map_or(Answer::Silent, Answer::Says)
        };
        let (others, here) = tokio::join!(futures::future::join_all(others), here);
        let mut says: BTreeMap<u64, Answer> = others.into_iter().collect();
        says.insert(self.node_id, here);
        says
    }

    /// What the nodes have against the pair that was asked about as number `n`.
    pub(super) fn agree_to(
        &self,
        n: usize,
        asked: &Asked,
        says: &BTreeMap<u64, Answer>,
    ) -> Option<Against> {
        let of = |answer: &Answer| match answer {
            Answer::Says(says) => says.pairs.get(n).copied(),
            Answer::IsOlder | Answer::Silent => None,
        };
        let as_files = |a: &Answer| matches!(a, Answer::Says(says) if says.as_files.contains(&asked.namespace));
        if says.values().any(as_files) {
            return Some(Against::Files);
        }
        if !disagree(n, says).is_empty() {
            return Some(Against::Node);
        }
        for shard in [asked.pair.0, asked.pair.1] {
            let leader = self.store.shard_leader(shard);
            let Some(says) = leader.and_then(|leader| says.get(&leader)) else {
                return Some(Against::NoLeader);
            };
            if !of(says).is_some_and(|of| of.is_quiet) {
                return Some(Against::Leader);
            }
        }
        None
    }

    /// Once a day, of the pairs that have been due for long. Returns of which.
    pub(super) fn tell(
        &self,
        due: &[Asked],
        held: &HashMap<Pair, Against>,
        against: &HashMap<Pair, Vec<u64>>,
        map: &Topology,
    ) -> Vec<Pair> {
        let long = self.after(map) + self.rest(map);
        let every = HOUR * 24 / self.pace.faster.max(1);
        let mut told = Vec::new();
        for asked in due.iter().filter(|asked| asked.quiet >= long) {
            let Some(why) = held.get(&asked.pair) else {
                continue;
            };
            let mut quiet = self.room.quiet();
            if quiet.is_to_tell(asked.pair, every, Instant::now()) {
                let (lower, upper) = asked.pair;
                let days = asked.quiet.as_secs() / (24 * 3600);
                let nodes = against.get(&asked.pair).map_or(&[][..], Vec::as_slice);
                tracing::warn!(lower = %lower.0, upper = %upper.0, namespace = %asked.namespace.0, days, held_back_by = why.as_str(), ?nodes, "two shards have been quiet for long and are not merged");
                told.push(asked.pair);
            }
        }
        told
    }

    /// Whether the pair may still be merged, by all that this node knows at this moment.
    async fn is_still_free(&self, asked: &Asked, memory: &mut Memory) -> bool {
        let map = self.control.state().topology().await;
        self.look(memory, &map).await;
        self.look_at_pairs(memory, &map).await;
        map.by_itself.is_on()
            && self.due(&map).iter().any(|due| due.pair == asked.pair)
            && self.what_stops_all(&map).await.is_none()
            && self.held_here(asked, &map).await.is_none()
    }

    /// Reserve the merge. The request is on record first (`I-A7`); the outcome is the split
    /// driver's to record, if there is something to merge then. Returns what holds it back for
    /// longer than a moment.
    async fn begin(&self, asked: Asked, memory: &mut Memory) -> Option<Against> {
        if !self.is_still_free(&asked, memory).await {
            return None;
        }
        let (lower, upper) = asked.pair;
        let what = audit_text!["merge of shard ", lower, " into ", upper];
        let asks = ": requested by the cluster itself, because both are quiet";
        if let Err(e) = self.record(audit_text![what.clone(), asks]).await {
            tracing::warn!(lower = %lower.0, error = %e, "two shards are not merged: the audit log does not take the request");
            return Some(Against::Audit);
        }
        if !self.is_still_free(&asked, memory).await {
            let ends = ": not asked for, as things have changed since";
            self.record_the_end(audit_text![what, ends]).await;
            return None;
        }
        let cmd = ControlCommand::PrepareMerge {
            lower_shard_id: lower,
            upper_shard_id: upper,
        };
        let done = self.control.submit(cmd).await;
        self.asked_for(asked.pair, what, done).await
    }

    /// What the control plane said to the request.
    pub(super) async fn asked_for(
        &self,
        pair: Pair,
        what: AuditText,
        done: std::io::Result<ControlResponse>,
    ) -> Option<Against> {
        let (lower, upper) = (pair.0 .0, pair.1 .0);
        let mut held = None;
        let ends = match done {
            Ok(ControlResponse::MergePrepared { number }) => {
                self.gauges.merges.inc();
                tracing::info!(%lower, %upper, number, "two shards are merged by themselves");
                None
            }
            Ok(refused) => {
                tracing::warn!(%lower, %upper, ?refused, "two shards are not merged");
                self.room.quiet().is_refused(pair, Instant::now());
                held = Some(Against::Refused);
                Some(": refused by the control plane")
            }
            // Then nothing was written (see `submit`).
            Err(e) if e.to_string().contains("forward request to") => {
                tracing::warn!(%lower, %upper, error = %e, "two shards are not merged: another node leads the control plane now");
                Some(": not asked for, as this node does not lead any more")
            }
            Err(e) => {
                tracing::warn!(%lower, %upper, error = %e, "whether two shards are merged is not known");
                None
            }
        };
        if let Some(ends) = ends {
            self.record_the_end(audit_text![what, ends]).await;
        } else {
            // It can be given up before the next look, which would not see that there was one. The
            // pair would then be the first again, each minute.
            let asked = |shard: ShardId| shard == pair.0 || shard == pair.1;
            self.room.quiet().forget(asked);
        }
        held
    }
}
