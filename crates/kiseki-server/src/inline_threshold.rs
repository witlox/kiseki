//! How large an object may be that a shard keeps in its log (ADR-030 §3).
//!
//! Each shard's leader decides it from the system disks of the shard's members (`I-SF1`,
//! `I-SF2`) and from how much of its log such objects take up (`I-SF7`). The log carries the
//! answer to the other nodes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::inline_budget_kernel::{
    classify_threshold_reason_code, effective_inline_threshold_under_mbps,
    is_system_disk_hard_breached, is_system_disk_soft_reached,
    select_threshold_under_disk_pressure,
};
use kiseki_log::raft::MembershipView;
use kiseki_log::raft_shard_store::RaftShardStore;
use kiseki_log::shard::{InlineNow, ShardConfig};
use kiseki_log::shard_inline_threshold::{compute_shard_inline_threshold, InlineThroughputGuard};
use kiseki_log::traits::LogOps;

use crate::metrics::KisekiMetrics;

const METRIC: &str = "kiseki_node_metadata_capacity_bytes";
/// `I-SF7`: how far back the rate of a shard's inline writes is measured.
const WINDOW: Duration = Duration::from_secs(10);
/// How long a shard keeps to the floor after its log took in too much: what was measured then
/// has to be out of the window, and at most.
const SHORTEST: Duration = Duration::from_secs(WINDOW.as_secs() + 1);
const LONGEST: Duration = Duration::from_secs(600);
/// How long a change may take to get into a shard's log. Until then the shard gets no other.
const IN_LOG_WITHIN: Duration = Duration::from_secs(30);

/// The system disk of a node, as the node says itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Disk {
    pub used: u64,
    pub soft_limit: u64,
    pub hard_limit: u64,
    /// What small objects may still take.
    pub budget: u64,
}

impl Disk {
    /// From the text of a node's `/metrics`. `None`: it does not say all of it.
    pub fn from_metrics(text: &str) -> Option<Self> {
        let of = |kind: &str| {
            let name = format!("{METRIC}{{kind=\"{kind}\"}}");
            let value = text.lines().find_map(|line| line.strip_prefix(&name))?;
            value.trim().parse::<u64>().ok()
        };
        Some(Self {
            used: of("used")?,
            soft_limit: of("soft_limit")?,
            hard_limit: of("hard_limit")?,
            budget: of("small_file_budget")?,
        })
        .filter(Self::is_known)
    }

    fn of_this_node(metrics: &KisekiMetrics) -> Option<Self> {
        let of = |kind| {
            let gauge = &metrics.node_metadata_capacity_bytes;
            u64::try_from(gauge.with_label_values(&[kind]).get()).unwrap_or(0)
        };
        Some(Self {
            used: of("used"),
            soft_limit: of("soft_limit"),
            hard_limit: of("hard_limit"),
            budget: of("small_file_budget"),
        })
        .filter(Self::is_known)
    }

    /// A node that has not measured its disk yet, or cannot, says 0.
    fn is_known(&self) -> bool {
        self.hard_limit > 0
    }
}

/// Why a shard's threshold is what it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Normal,
    /// The system disk of a member has reached its soft limit.
    SoftLimit,
    /// The system disk of a member is over its hard limit.
    HardLimit,
    /// There is no room for more, though no disk is at a limit.
    Floor,
    /// Small objects take up too much of the shard's log.
    LogRate,
}

impl Reason {
    pub const ALL: [Self; 5] = [
        Self::Normal,
        Self::SoftLimit,
        Self::HardLimit,
        Self::Floor,
        Self::LogRate,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::SoftLimit => "soft_limit",
            Self::HardLimit => "hard_limit",
            Self::Floor => "floor",
            Self::LogRate => "log_rate",
        }
    }
}

/// The threshold of a shard whose members have these system disks, and why.
fn decide(
    disks: &[Disk],
    deltas: u64,
    config: &ShardConfig,
    mbps: u64,
    mbps_limit: u64,
) -> Option<(u64, Reason)> {
    let floor = config.inline_floor_bytes;
    let Some(budget) = disks.iter().map(|d| d.budget).min() else {
        // The rate is known all the same.
        return (mbps > mbps_limit).then_some((floor, Reason::LogRate));
    };
    let room = compute_shard_inline_threshold(budget, deltas, floor, config.inline_ceiling_bytes);
    let hard = disks
        .iter()
        .any(|d| is_system_disk_hard_breached(d.used, d.hard_limit));
    let soft = disks
        .iter()
        .any(|d| is_system_disk_soft_reached(d.used, d.soft_limit));
    let by_disk = select_threshold_under_disk_pressure(hard, in_steps(room, floor), floor);
    let threshold = effective_inline_threshold_under_mbps(mbps, mbps_limit, by_disk, floor);
    let reason = match classify_threshold_reason_code(hard, soft, by_disk, floor) {
        3 if hard => Reason::HardLimit,
        1 => Reason::SoftLimit,
        3 => Reason::Floor,
        _ if threshold != by_disk => Reason::LogRate,
        _ => Reason::Normal,
    };
    Some((threshold, reason))
}

/// Down to a power of two: the room changes with every write, and each new threshold is an
/// entry in the log.
fn in_steps(room: u64, floor: u64) -> u64 {
    room.checked_ilog2().map_or(0, |log| 1 << log).max(floor)
}

/// What one shard's log has taken in by small objects.
struct Rate {
    guard: InlineThroughputGuard,
    /// As the log counted them last.
    counted: u64,
    /// Until when small objects stay out of the log. At the floor hardly any get in, so that
    /// the rate falls says nothing about what comes back after it.
    out_until: Option<Instant>,
    /// For how long they stayed out the last time.
    out_for: Duration,
    /// Whether the last decision was made with them kept out.
    was_out: bool,
}

impl Rate {
    fn new(limit: u64, counted: u64) -> Self {
        Self {
            guard: InlineThroughputGuard::with_limit(WINDOW, limit),
            counted,
            out_until: None,
            out_for: Duration::ZERO,
            was_out: false,
        }
    }

    /// The log has `counted` in all.
    fn counts(&mut self, counted: u64, now: Instant) {
        let new = counted.saturating_sub(std::mem::replace(&mut self.counted, counted));
        if new > 0 {
            self.guard.record(now, new);
        }
    }

    /// What decides, in MB/s: over the limit for as long as small objects stay out. If the log
    /// takes in too much again soon after they came back, they stay out twice as long.
    fn mbps(&mut self, now: Instant) -> u64 {
        let (mbps, limit) = (self.guard.current_mbps(now), self.guard.mbps_limit());
        if self.out_until.is_some_and(|until| now < until) {
            return mbps.max(limit.saturating_add(1));
        }
        if mbps > limit {
            let since = self.out_until.map(|until| now.duration_since(until));
            let again = since.is_some_and(|since| since < self.out_for * 2);
            let twice = if again { self.out_for * 2 } else { SHORTEST };
            self.out_for = twice.min(LONGEST);
            self.out_until = Some(now + self.out_for);
        }
        mbps
    }

    /// Whether small objects have to go out now, or may come back.
    fn turns(&mut self, now: Instant) -> bool {
        (self.mbps(now) > self.guard.mbps_limit()) != self.was_out
    }
}

/// A change on its way into a shard's log, and whether it got there.
type Change = tokio::task::JoinHandle<bool>;

/// The changes that are on their way. A shard without a majority holds up no other one.
#[derive(Default)]
struct Changes(HashMap<ShardId, Change>);

impl Changes {
    /// Whether the last change of the shard got into its log, or `None` while it is on its way.
    async fn settled(&mut self, shard: ShardId) -> Option<bool> {
        if !self.0.get(&shard).is_none_or(Change::is_finished) {
            return None;
        }
        match self.0.remove(&shard) {
            Some(change) => Some(change.await.unwrap_or(false)),
            None => Some(true),
        }
    }
}

pub struct InlineThresholds {
    pub log: Arc<RaftShardStore>,
    pub metrics: KisekiMetrics,
    pub gateway: Arc<parking_lot::RwLock<Option<Weak<kiseki_gateway::InMemoryGateway>>>>,
    pub node: NodeId,
    /// Where the other nodes serve their metrics, those that joined later included.
    pub others: Box<dyn Fn() -> BTreeMap<NodeId, String> + Send + Sync>,
    pub mbps_limit: u64,
    /// How often the disks are looked at.
    pub every: Duration,
}

impl InlineThresholds {
    pub async fn run(self) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut disks: BTreeMap<NodeId, (Disk, Instant)> = BTreeMap::new();
        let mut rates: HashMap<ShardId, Rate> = HashMap::new();
        let mut reasons: HashMap<ShardId, Reason> = HashMap::new();
        let mut changes = Changes::default();
        let mut silent: HashSet<NodeId> = HashSet::new();
        let mut looked: Option<Instant> = None;
        loop {
            tick.tick().await;
            let now = Instant::now();
            let all = looked.is_none_or(|at| now.duration_since(at) >= self.every);
            if all {
                looked = Some(now);
                self.look_at_disks(&mut disks, &mut silent, now).await;
            }
            let shards = self.log.shard_ids();
            let leads = |shard: &ShardId| self.log.is_shard_leader(*shard);
            let led: HashSet<ShardId> = shards.iter().copied().filter(leads).collect();
            rates.retain(|shard, _| led.contains(shard));
            reasons.retain(|shard, _| led.contains(shard));
            for shard in shards {
                if let Some(rate) = self.rate_of(&mut rates, shard, now, &led).await {
                    let settled = changes.settled(shard).await;
                    if settled.is_some_and(|done| !done || all || rate.turns(now)) {
                        let change = self.shard(shard, &disks, rate, &mut reasons, now).await;
                        changes.0.extend(change.map(|change| (shard, change)));
                    }
                }
                self.tell_gateway(shard).await;
            }
            self.show(&reasons);
        }
    }

    /// On every node, every second: its own gateway does what the log says, not only after the
    /// next look at the disks.
    async fn tell_gateway(&self, shard: ShardId) {
        let says = self.log.inline_now(shard).await;
        let gateway = self.gateway.read().as_ref().and_then(Weak::upgrade);
        if let (Some(says), Some(gateway)) = (says, gateway) {
            gateway.set_shard_inline_threshold(shard, says.threshold);
        }
    }

    /// An answer that is missing leaves the last one valid for three rounds.
    async fn look_at_disks(
        &self,
        disks: &mut BTreeMap<NodeId, (Disk, Instant)>,
        silent: &mut HashSet<NodeId>,
        now: Instant,
    ) {
        if let Some(disk) = Disk::of_this_node(&self.metrics) {
            disks.insert(self.node, (disk, now));
        }
        let asked = (self.others)().into_iter().map(|(node, url)| async move {
            let text = crate::web::aggregator::reqwest_get_body(&url).await;
            let disk = text.and_then(|text| Disk::from_metrics(&text));
            (node, url, disk)
        });
        for (node, url, disk) in futures::future::join_all(asked).await {
            if let Some(disk) = disk {
                disks.insert(node, (disk, now));
                silent.remove(&node);
            } else if silent.insert(node) {
                tracing::warn!(
                    node = node.0,
                    url,
                    "a node does not say how full its system disk is: the thresholds of small objects are decided without it",
                );
            }
        }
        disks.retain(|_, (_, at)| now.duration_since(*at) <= self.every * 3);
    }

    /// What the log of a shard that this node leads takes in, counted up to now.
    async fn rate_of<'a>(
        &self,
        rates: &'a mut HashMap<ShardId, Rate>,
        shard: ShardId,
        now: Instant,
        led: &HashSet<ShardId>,
    ) -> Option<&'a mut Rate> {
        if !led.contains(&shard) {
            return None;
        }
        let InlineNow { bytes: counted, .. } = self.log.inline_now(shard).await?;
        let rate = rates.entry(shard);
        let rate = rate.or_insert_with(|| Rate::new(self.mbps_limit, counted));
        rate.counts(counted, now);
        Some(rate)
    }

    /// Decide for one shard. `Some`: the log has to be told.
    async fn shard(
        &self,
        shard: ShardId,
        disks: &BTreeMap<NodeId, (Disk, Instant)>,
        rate: &mut Rate,
        reasons: &mut HashMap<ShardId, Reason>,
        now: Instant,
    ) -> Option<Change> {
        let info = match self.log.shard_health(shard).await {
            Ok(info) => info,
            Err(e) => {
                tracing::debug!(shard_id = %shard.0, error = %e, "inline threshold: the shard does not answer");
                return None;
            }
        };
        let mbps = rate.mbps(now);
        rate.was_out = mbps > self.mbps_limit;
        let members = self.log.membership_view(shard)?;
        let (threshold, reason) = decide(
            &of_members(&members, disks),
            info.delta_count,
            &info.config,
            mbps,
            self.mbps_limit,
        )?;
        if reasons.insert(shard, reason) != Some(reason) {
            tell(shard, reason, threshold);
        }
        (threshold != info.config.inline_threshold_bytes)
            .then(|| self.commit(shard, info.config, threshold))
    }

    fn commit(&self, shard: ShardId, mut config: ShardConfig, threshold: u64) -> Change {
        let previous = std::mem::replace(&mut config.inline_threshold_bytes, threshold);
        let log = Arc::clone(&self.log);
        tokio::spawn(async move {
            let change = log.submit_shard_config(shard, config);
            let error = match tokio::time::timeout(IN_LOG_WITHIN, change).await {
                Ok(Ok(())) => {
                    tracing::info!(shard_id = %shard.0, previous, threshold, "inline threshold changed");
                    return true;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "the log did not take it in time".to_owned(),
            };
            tracing::warn!(shard_id = %shard.0, error, "inline threshold not changed");
            false
        })
    }

    /// How many of the shards that this node leads have their threshold for which reason.
    fn show(&self, reasons: &HashMap<ShardId, Reason>) {
        for reason in Reason::ALL {
            let shards = reasons.values().filter(|r| **r == reason).count();
            self.metrics
                .shard_inline_threshold_reason
                .with_label_values(&[reason.as_str()])
                .set(i64::try_from(shards).unwrap_or(i64::MAX));
        }
    }
}

/// The disks that are known of the nodes that have the shard. One that does not vote keeps what
/// is in the log as the others do (`I-SF5`).
fn of_members(view: &MembershipView, disks: &BTreeMap<NodeId, (Disk, Instant)>) -> Vec<Disk> {
    let members = view.voters.union(&view.learners);
    members
        .filter_map(|id| disks.get(&NodeId(*id)).map(|(d, _)| *d))
        .collect()
}

/// `I-SF2`: over the hard limit is an alert.
fn tell(shard: ShardId, reason: Reason, threshold: u64) {
    let (shard_id, reason_is) = (shard.0, reason.as_str());
    match reason {
        Reason::HardLimit => tracing::error!(
            %shard_id, threshold, reason = reason_is,
            "the system disk of a member is over its hard limit: only the smallest objects still go into this shard's log",
        ),
        Reason::SoftLimit | Reason::Floor => tracing::warn!(
            %shard_id, threshold, reason = reason_is,
            "the system disks of this shard's members have no room for small objects",
        ),
        Reason::LogRate => tracing::warn!(
            %shard_id, threshold, reason = reason_is,
            "small objects take up more of this shard's log than KISEKI_RAFT_INLINE_MBPS",
        ),
        Reason::Normal => tracing::info!(%shard_id, threshold, "inline threshold: normal"),
    }
}

#[cfg(test)]
#[path = "inline_threshold_tests.rs"]
mod tests;
