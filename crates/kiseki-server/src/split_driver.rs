//! I-L17, I-L14: carries a prepared split or merge through (ADR-033 §3a,
//! ADR-034 §2a).
//!
//! The control plane reserves a split, and the log of the shard that is split
//! decides it. This runs on every node and acts for the shards that the
//! node leads. It begins the split in the shard's log and takes the outcome to
//! the map. What is between the two, stopping the voters, the cut and the new
//! shard's birth, is the log's own (`kiseki-log`). Everything here is read
//! anew at each step, so whoever leads the shard next goes on from there.
//!
//! A merge is a split that gives everything to the shard above. That one is
//! there already, so instead of a birth its leader joins the part to it, and
//! what the map change moves is the shard that gave.

mod opened;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_audit::audit_text;
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_log::splitting::Splits;
use kiseki_log::{LogError, LogOps, RaftShardStore};

use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::merges::PreparedMerge;
use crate::cluster_control::splits::PreparedSplit;
use crate::cluster_control::state_machine::ShardOwner;
use crate::cluster_control::{ControlCommand, OpenRaftControlStore};
use crate::leaders::Leaders;
use opened::Opened;

/// Writes to the upper half wait from the begin to the map change.
const TICK: Duration = Duration::from_millis(100);

/// A step that failed is not repeated before.
const RETRY: Duration = Duration::from_secs(1);

/// How long the new shard may take to get a leader before the split is given
/// up. Nothing waits for it: the split has not begun.
const BEGIN_WITHIN: Duration = Duration::from_secs(30);

/// How long the leader of a shard that is cut may lack the new shard before it lets another
/// voter lead: only one that has it can take the split to the map, and until then the keys
/// that went take no writes.
const LACKS_IT: Duration = Duration::from_secs(5);

/// The split or merge that this leader is at.
struct At {
    number: u64,
    since: Instant,
    opened: Opened,
}

impl At {
    fn new(number: u64) -> Self {
        let (since, opened) = (Instant::now(), Opened::default());
        Self {
            number,
            since,
            opened,
        }
    }
}

/// What the leader of the shard that is split does next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// Nothing: the log's own supervisor is at work, or there is no split.
    Wait,
    /// Give a new shard its first members.
    Open,
    /// Begin the split in the shard's log.
    Begin,
    /// Rule it out there.
    GiveUp,
    /// It is ruled out there: end the reservation.
    Abandon,
    /// It is cut, and the new shard is born: change the map.
    Record,
    /// The map has it, and the other shard wants the counts: nothing changes them any more.
    Seal(u64),
    /// The map has it: end it in the shard's log.
    End(u64),
    /// It is cut, and neither reserved nor in the map. It cannot come to this.
    Lost,
}

/// What is known here of the shard that takes the part.
#[derive(Clone, Copy, Debug, Default)]
struct Taker {
    /// The split or merge can begin.
    ready: bool,
    /// Its log has the part.
    took: bool,
    /// The map says so.
    in_map: bool,
    /// How far it is with the counts.
    counts: Handover,
}

/// How far the shard that takes the part is with the counts of the other one (ADR-034 §2b).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Handover {
    /// It has them all, or gets none: a split, and a merge that an older node joined.
    #[default]
    Over,
    /// It waits until they stand still.
    Wanted,
    /// It is reading them.
    Reading,
    /// A read pin is still in the way.
    Pinned,
}

/// What the control plane has reserved for a shard.
#[derive(Clone, Debug)]
enum Reserved {
    Split(PreparedSplit),
    Merge(PreparedMerge),
}

impl Reserved {
    fn number(&self) -> u64 {
        match self {
            Self::Split(p) => p.number,
            Self::Merge(p) => p.number,
        }
    }

    /// The shard that takes the part.
    fn taker(&self) -> ShardId {
        match self {
            Self::Split(p) => p.new,
            Self::Merge(p) => p.upper,
        }
    }

    /// The commands that end it: made, and given up.
    fn ends(&self) -> [ControlCommand; 2] {
        match self {
            Self::Split(p) => {
                let abandon = ControlCommand::AbandonSplit {
                    source_shard_id: p.source,
                    new_shard_id: p.new,
                };
                [p.record(), abandon]
            }
            Self::Merge(p) => [p.record(), p.abandon()],
        }
    }
}

/// The split or merge to look at: its number, the shard that takes the part,
/// and whether that is all there is. One that the shard's log has not ended
/// comes before the next one that is reserved.
fn current(reserved: Option<&Reserved>, log: &Splits) -> Option<(u64, ShardId, bool)> {
    let whole = |r: &Reserved| matches!(r, Reserved::Merge(_));
    let reserved = reserved.map(|r| (r.number(), r.taker(), whole(r)));
    let begun = log.begun().map(|b| (b.number, b.child, b.whole));
    begun.or(reserved)
}

/// The next step of split `number` for a shard whose log says `log`. This
/// leader knows of the split since `waited`.
fn next(number: u64, reserved: bool, log: &Splits, taker: Taker, waited: Duration) -> Step {
    let late = waited > BEGIN_WITHIN;
    if log.child(number).is_some() {
        return match (taker.in_map, reserved) {
            (true, _) if taker.took => match taker.counts {
                Handover::Over => Step::End(number),
                Handover::Wanted => Step::Seal(number),
                Handover::Reading | Handover::Pinned => Step::Wait,
            },
            (false, true) if taker.took => Step::Record,
            (false, false) if late => Step::Lost,
            _ => Step::Wait,
        };
    }
    if !reserved || log.begun().is_some() {
        Step::Wait
    } else if log.ruled_out(number) {
        Step::Abandon
    } else if late {
        Step::GiveUp
    } else if taker.ready {
        Step::Begin
    } else {
        Step::Open
    }
}

/// What the loop needs.
pub(crate) struct SplitDriver {
    pub(crate) store: Arc<RaftShardStore>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    pub(crate) node_id: u64,
}

impl SplitDriver {
    /// Run until the process ends. Each shard has a task of its own: a step
    /// takes as long as the shard or the control plane has no majority, and
    /// that must not hold up the split of another shard.
    pub(crate) fn spawn(self) {
        let handle = self.store.raft_runtime_handle();
        let driver = Arc::new(self);
        handle.spawn(async move {
            let mut tasks: HashMap<ShardId, tokio::task::JoinHandle<()>> = HashMap::new();
            loop {
                tasks.retain(|_, task| !task.is_finished());
                for shard in driver.store.shard_ids() {
                    let drive = || tokio::spawn(Arc::clone(&driver).drive(shard));
                    tasks.entry(shard).or_insert_with(drive);
                }
                tokio::time::sleep(TICK).await;
            }
        });
    }

    /// Take step after step for `shard`, whenever this node leads it.
    async fn drive(self: Arc<Self>, shard: ShardId) {
        let mut at = At::new(0);
        let mut told = false;
        while self.store.has_shard(shard) {
            tokio::time::sleep(TICK).await;
            if !self.store.is_shard_leader(shard) {
                at = At::new(0);
                told = false;
                continue;
            }
            if !told {
                told = self.tell_range(shard).await;
            }
            let joined = self.join(shard).await;
            self.take_counts(shard).await;
            if let Err(e) = joined.and(self.step(shard, &mut at).await) {
                tracing::warn!(shard_id = %shard.0, error = %e, "split: step failed; trying again");
                tokio::time::sleep(RETRY).await;
            }
        }
    }

    /// Take over the part of a shard that is merged into `upper`, once it is
    /// cut. This node leads `upper`.
    async fn join(&self, upper: ShardId) -> Result<(), String> {
        let Some(merge) = self.control.state().merge_into(upper).await else {
            return Ok(());
        };
        let log = self.store.splits(merge.lower).await;
        let log = log.map_err(|e| e.to_string())?;
        if log.child(merge.number).is_none() || self.store.has_joined(upper, merge.lower).await {
            return Ok(());
        }
        let joined = self.store.join(upper, merge.lower).await;
        if let Err(e) = joined {
            // It asked for the round that raises the floor, or lost the lead.
            tracing::debug!(shard_id = %upper.0, from = %merge.lower.0, error = %e, "merge: not joined yet");
        }
        Ok(())
    }

    /// Take the counts of a shard that was merged into `upper`, which this node leads, once
    /// nothing changes them any more.
    async fn take_counts(&self, upper: ShardId) {
        match self.store.take_counts(upper).await {
            Ok(false) => {}
            Ok(true) => tracing::info!(shard_id = %upper.0, "merge: the counts are taken over"),
            // The other one is not sealed here yet, or this node lost the lead.
            Err(e) => {
                tracing::debug!(shard_id = %upper.0, error = %e, "merge: the counts are not all here yet");
            }
        }
    }

    /// How far `taker` is with the counts of `shard`, by this node's replicas.
    async fn handover(&self, shard: ShardId, taker: ShardId) -> Handover {
        let wanted = self.store.counts(taker).await;
        if !wanted.is_ok_and(|c| c.taking().is_some_and(|t| t.from == shard)) {
            return Handover::Over;
        }
        if self.store.counts(shard).await.is_ok_and(|c| c.sealed()) {
            return Handover::Reading;
        }
        // A read pin keeps what is deleted only where the chunk is counted. One from before the
        // taker was split off is only here, and ends within minutes.
        let has_pins = self.store.has_pins_of(taker, shard).await;
        if has_pins.is_ok_and(|has| has) {
            Handover::Wanted
        } else {
            Handover::Pinned
        }
    }

    /// The range of `shard` in this node's replica of its log.
    async fn range(&self, shard: ShardId) -> Option<([u8; 32], [u8; 32])> {
        let info = LogOps::shard_health(&*self.store, shard).await.ok()?;
        Some((info.range_start, info.range_end))
    }

    /// Give the log of `shard`, which this node leads, the range that the map
    /// has for it: a namespace is made with several shards, and each log
    /// believes at first that it has every key. Whether that is over.
    async fn tell_range(&self, shard: ShardId) -> bool {
        let mapped = self.control.state().mapped_range(shard).await;
        let Some((start, end)) = mapped else {
            // The bootstrap shard, or the map is not here yet.
            return false;
        };
        if self.range(shard).await == mapped {
            return true;
        }
        match self.store.tell_range(shard, start, end).await {
            // A split or a merge has made its range.
            Ok(()) | Err(LogError::ShardBusy { .. }) => true,
            Err(e) => {
                tracing::debug!(shard_id = %shard.0, error = %e, "range not told yet");
                false
            }
        }
    }

    /// Whether this node's replicas know of nothing that `shard` has begun,
    /// and of nothing that was merged into it and is not ended, and that it has all counts, and its log
    /// and the map give it the same range. A part that is cut by another range
    /// would fit nowhere.
    async fn is_settled(&self, shard: ShardId) -> bool {
        let mapped = self.control.state().mapped_range(shard).await;
        if mapped.is_none() || self.range(shard).await != mapped {
            return false;
        }
        // Its replica has the join, as it has the range. That of the other shard can be behind.
        let counts = self.store.counts(shard).await;
        if !counts.is_ok_and(|c| c.taking().is_none()) {
            return false;
        }
        let mut shards = self.control.state().merged_into(shard).await;
        shards.push(shard);
        for shard in shards {
            let log = self.store.splits(shard).await;
            if !log.is_ok_and(|log| log.begun().is_none()) {
                return false;
            }
        }
        true
    }

    /// Whether `upper` can take what `lower` has: it is led, by voters that
    /// all have a replica of `lower`, and that are enough for its
    /// acknowledgements.
    async fn can_take(&self, lower: ShardId, upper: ShardId) -> bool {
        let view = |shard| self.store.membership_view(shard);
        let (Some(below), Some(above)) = (view(lower), view(upper)) else {
            return false;
        };
        let has = |n: &u64| below.voters.contains(n) || below.learners.contains(n);
        let min_acks = self.store.shard_min_acks(lower);
        above.leader.is_some()
            && above.voters.iter().all(has)
            && min_acks.is_some_and(|acks| above.voters.len() >= acks)
            && self.is_settled(upper).await
    }

    /// What is known here of the taker of a part of `shard`.
    async fn taker(&self, shard: ShardId, taker: ShardId, whole: bool) -> Taker {
        let state = self.control.state();
        if whole {
            return Taker {
                ready: self.is_settled(shard).await && self.can_take(shard, taker).await,
                took: self.store.has_joined(taker, shard).await,
                in_map: state.split_owner(shard).await == ShardOwner::Merged(taker),
                counts: self.handover(shard, taker).await,
            };
        }
        let owner = state.split_owner(taker).await;
        Taker {
            ready: self.is_settled(shard).await && self.store.shard_leader(taker).is_some(),
            // One whose log is gone was born long ago.
            took: self.store.closed(taker).is_some() || self.store.is_born(taker).await,
            in_map: matches!(owner, ShardOwner::Mapped(_) | ShardOwner::Merged(_)),
            counts: Handover::Over,
        }
    }

    /// `I-L12`: the new shard's group began on this node. It goes on with the voter that
    /// leads the fewest shards of the namespace, if this node still leads it. What does not
    /// work out is not tried again: the balance is kept as well as it can be, and no more.
    async fn place(&self, new: ShardId) {
        if !self.store.is_shard_leader(new) {
            return;
        }
        let draining = self.store.draining_nodes();
        let leaders = Leaders::new(Some(&self.control));
        let Some(to) = leaders.heir(&self.store, new, &draining).await else {
            return;
        };
        if to == self.node_id {
            return;
        }
        let gave = self.store.transfer_leader(new, to).await;
        tracing::info!(shard_id = %new.0, to, ?gave, "split: the new shard's leader");
    }

    /// The other nodes that have not opened `new`, and are not away.
    async fn lack(&self, new: ShardId, at: &mut At) -> Vec<u64> {
        let evicted = self.control.state().evicted_nodes().await;
        let others = self.registry.other_nodes();
        let others: Vec<u64> = others.filter(|n| !evicted.contains(&NodeId(*n))).collect();
        let waited = at.since.elapsed();
        at.opened.ask(&self.registry, new, &others, waited).await;
        at.opened.missing(&others, waited)
    }

    /// Let another voter lead `shard`: it is cut, and this node has not opened `new`. If
    /// nobody can, it is asked again.
    async fn give_away(&self, shard: ShardId, new: ShardId) {
        let mut not = self.store.draining_nodes();
        not.insert(self.node_id);
        let mut leaders = Leaders::new(Some(&self.control));
        let gave = leaders.hand_over(&self.store, shard, &not).await;
        tracing::warn!(shard_id = %shard.0, new = %new.0, ?gave, "split: the new shard is not open here, so another node is to lead the shard that is split");
        tokio::time::sleep(RETRY).await;
    }

    /// Take the next step for `shard`, which this node leads.
    async fn step(&self, shard: ShardId, at: &mut At) -> Result<(), String> {
        let state = self.control.state();
        let split = state.prepared_split(shard).await.map(Reserved::Split);
        let merge = state.prepared_merge(shard).await.map(Reserved::Merge);
        let reserved = split.or(merge);
        let log = self.store.splits(shard).await.map_err(|e| e.to_string())?;
        let Some((number, taker, whole)) = current(reserved.as_ref(), &log) else {
            return Ok(());
        };
        if at.number != number {
            *at = At::new(number);
        }
        let reserved = reserved.filter(|r| r.number() == number);
        let mut here = self.taker(shard, taker, whole).await;
        let is_cut = log.child(number).is_some();
        let mut missing = Vec::new();
        // Once it has begun, nothing waits for the other nodes: keys of the shard stand still.
        let has_begun = is_cut || log.begun().is_some_and(|b| b.number == number);
        if here.ready && !whole && !has_begun {
            missing = self.lack(taker, at).await;
            here.ready = missing.is_empty();
        }
        if is_cut && !whole && !self.store.has_shard(taker) && at.since.elapsed() > LACKS_IT {
            self.give_away(shard, taker).await;
        }
        let step = next(number, reserved.is_some(), &log, here, at.since.elapsed());
        if step == Step::GiveUp && !missing.is_empty() {
            tracing::warn!(shard_id = %shard.0, new = %taker.0, nodes = ?missing, "split: given up, because these nodes have not opened the new shard");
        }
        let done = match (step, reserved) {
            (Step::End(number), _) => {
                if !whole {
                    self.place(taker).await;
                }
                self.store.end_split(shard, number).await
            }
            (Step::Seal(number), _) => self.store.seal_counts(shard, number).await,
            (Step::Lost, _) => {
                return Err(format!(
                    "split {number} is cut, and the control plane does not know it: nothing takes \
                     the keys that go to shard {} any more",
                    taker.0
                ))
            }
            (Step::Wait, _) | (_, None) | (Step::Open, Some(Reserved::Merge(_))) => return Ok(()),
            (Step::Open, Some(Reserved::Split(_))) => {
                // Until every member has opened it, it finds no majority.
                if let Err(e) = self.store.initialize_shard_async(taker).await {
                    tracing::debug!(shard_id = %taker.0, error = %e, "split: the new shard is not open yet");
                }
                return Ok(());
            }
            (Step::Begin, Some(Reserved::Split(p))) => {
                let begun = self.store.begin_split(shard, number, taker, p.midpoint);
                begun.await
            }
            (Step::Begin, Some(Reserved::Merge(_))) => {
                self.store.begin_merge(shard, number, taker).await
            }
            (Step::GiveUp, Some(_)) => self.store.abort_split(shard, number).await,
            (Step::Abandon, Some(r)) => {
                let [_, abandon] = r.ends();
                return self.carry_out(shard, &r, abandon, "given up").await;
            }
            (Step::Record, Some(r)) => {
                let [record, _] = r.ends();
                return self.carry_out(shard, &r, record, "made").await;
            }
        };
        done.map_err(|e| format!("{step:?}: {e}"))
    }

    /// Submit what the shard's log has decided, and record it. The request
    /// was recorded before the split was prepared (I-A7).
    async fn carry_out(
        &self,
        shard: ShardId,
        reserved: &Reserved,
        cmd: ControlCommand,
        outcome: &'static str,
    ) -> Result<(), String> {
        let done = self.registry.split(cmd).await;
        done.map_err(|e| e.message().to_owned())?;
        let (taker, number) = (reserved.taker(), reserved.number());
        let kind = match reserved {
            Reserved::Split(_) => "split of shard ",
            Reserved::Merge(_) => "merge of shard ",
        };
        tracing::info!(shard_id = %shard.0, taker = %taker.0, number, "{kind}{outcome}");
        let what = audit_text![kind, shard, " into ", taker, ": ", outcome];
        let event = crate::drain_driver::node_lifecycle_event(self.node_id, "control-plane", what);
        // Writes wait for what comes next, and need not for this.
        let audit = Arc::clone(&self.audit);
        tokio::spawn(async move {
            if let Err(e) = audit.append_committed(event).await {
                tracing::warn!(error = %e, "audit: the outcome of a split was not recorded");
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_control::store::ShardStoreApplyHook;
    use crate::cluster_control::ControlResponse;
    use kiseki_control::shard_topology::NamespaceShardMapStore;
    use openraft::type_config::async_runtime::WatchReceiver;
    use std::collections::BTreeMap;
    use std::future::Future;

    const LED: Taker = Taker {
        ready: true,
        took: false,
        in_map: false,
        counts: Handover::Over,
    };

    const LATE: Duration = Duration::from_secs(31);

    fn prepared(number: u64) -> PreparedSplit {
        PreparedSplit {
            number,
            namespace_id: "ns".into(),
            source: ShardId(uuid::Uuid::from_u128(10)),
            new: ShardId(uuid::Uuid::from_u128(11)),
            midpoint: [0x80; 32],
            leader: NodeId(1),
            members: vec![NodeId(1)],
        }
    }

    /// Before the cut a split begins, or is given up; what the log has ruled
    /// out ends.
    #[test]
    fn a_prepared_split_begins_once_the_new_shard_has_a_leader() {
        let step = |log: &Splits, new, waited| next(5, true, log, new, waited);
        let none = Splits::default();
        let now = Duration::ZERO;
        assert_eq!(step(&none, Taker::default(), now), Step::Open);
        assert_eq!(step(&none, LED, now), Step::Begin);
        assert_eq!(step(&none, LED, LATE), Step::GiveUp);
        assert_eq!(step(&none, Taker::default(), LATE), Step::GiveUp);
        let begun = Splits::for_tests(5, true, false);
        assert_eq!(step(&begun, LED, LATE), Step::Wait, "the log decides");
        let aborted = Splits::for_tests(5, false, false);
        assert_eq!(step(&aborted, LED, now), Step::Abandon);
        let earlier = Splits::for_tests(4, false, false);
        assert_eq!(step(&earlier, LED, now), Step::Begin);
    }

    /// After the cut it goes only forward: the birth, the map, the end.
    #[test]
    fn a_cut_split_is_recorded_after_the_birth_and_ended_after_the_map() {
        let cut = Splits::for_tests(5, true, true);
        let born = Taker { took: true, ..LED };
        let in_map = Taker {
            in_map: true,
            ..born
        };
        assert_eq!(next(5, true, &cut, LED, LATE), Step::Wait);
        assert_eq!(next(5, true, &cut, born, LATE), Step::Record);
        // The reservation is over with the map change.
        assert_eq!(next(5, false, &cut, in_map, LATE), Step::End(5));
        assert_eq!(next(5, true, &cut, in_map, LATE), Step::End(5), "not twice");
        let unborn = Taker {
            took: false,
            ..in_map
        };
        assert_eq!(next(5, false, &cut, unborn, LATE), Step::Wait);
        // This node's control plane can be behind, but not for long.
        for new in [LED, born] {
            assert_eq!(next(5, false, &cut, new, Duration::ZERO), Step::Wait);
            assert_eq!(next(5, false, &cut, new, LATE), Step::Lost);
        }
    }

    /// ADR-034 §2b: a merge ends once the upper shard has the counts, and they stand still before
    /// it reads them.
    #[test]
    fn a_merge_ends_after_the_counts_are_taken() {
        let cut = Splits::for_tests(5, true, true).whole_for_tests();
        let step = |in_map, counts| {
            let taker = Taker {
                took: true,
                in_map,
                counts,
                ..LED
            };
            next(5, !in_map, &cut, taker, LATE)
        };
        assert_eq!(step(false, Handover::Wanted), Step::Record, "the map first");
        assert_eq!(step(true, Handover::Wanted), Step::Seal(5));
        assert_eq!(step(true, Handover::Reading), Step::Wait);
        assert_eq!(step(true, Handover::Over), Step::End(5));
    }

    /// `SplitShard` returns when the map has the new shard, so the next split
    /// can be reserved before the log has ended the one before.
    #[test]
    fn a_split_that_is_not_ended_comes_before_the_next() {
        let split = Reserved::Split(prepared(9));
        let cut = Splits::for_tests(5, true, true);
        let child = cut.begun().unwrap().child;
        assert_eq!(current(Some(&split), &cut), Some((5, child, false)));
        let ended = Splits::for_tests(5, false, true);
        assert_eq!(
            current(Some(&split), &ended),
            Some((9, split.taker(), false))
        );
        assert_eq!(current(None, &ended), None);
    }

    /// A merge is reserved like a split, and its log says which of the two it
    /// is when the reservation is over.
    #[test]
    fn a_merge_is_known_by_its_log() {
        let merge = Reserved::Merge(PreparedMerge {
            number: 9,
            namespace_id: "ns".into(),
            lower: ShardId(uuid::Uuid::from_u128(10)),
            upper: ShardId(uuid::Uuid::from_u128(12)),
        });
        let here = (9, merge.taker(), true);
        assert_eq!(current(Some(&merge), &Splits::default()), Some(here));
        let cut = Splits::for_tests(5, true, true);
        let child = cut.begun().unwrap().child;
        assert_eq!(current(Some(&merge), &cut), Some((5, child, false)));
        assert_eq!(
            current(None, &cut.whole_for_tests()),
            Some((5, child, true))
        );
    }

    struct Node {
        store: Arc<RaftShardStore>,
        control: Arc<OpenRaftControlStore>,
        map: Arc<NamespaceShardMapStore>,
    }

    /// A server's shards, control plane and split driver. `asked`: the other nodes that the
    /// driver asks whether they have a shard.
    async fn node(
        id: u64,
        peers: &BTreeMap<u64, String>,
        dir: &std::path::Path,
        asked: &[(u64, String)],
    ) -> Node {
        let shards = RaftShardStore::new(id, peers.clone(), Some(dir.join("shards")));
        let store = Arc::new(shards);
        let listener = store.ensure_listener_started(&peers[&id]);
        let hook = ShardStoreApplyHook::new(Arc::clone(&store), id);
        let map = Arc::new(NamespaceShardMapStore::new());
        let dir = dir.join("control");
        let control = OpenRaftControlStore::new(
            id,
            peers,
            Some(&dir),
            &listener,
            Arc::new(hook),
            id == 1,
            None,
            Some(Arc::clone(&map)),
            None,
        );
        let control = Arc::new(control.await.expect("control plane"));
        let registry = ControlRaftRegistry::new(Arc::clone(&control), id);
        let driver = SplitDriver {
            store: Arc::clone(&store),
            control: Arc::clone(&control),
            registry: Arc::new(
                registry.with_forwarding(crate::cluster_nodes::answering(asked.to_vec()), None),
            ),
            audit: Arc::new(kiseki_audit::store::AuditLog::new()),
            node_id: id,
        };
        driver.spawn();
        Node {
            store,
            control,
            map,
        }
    }

    async fn eventually<F: Future<Output = bool>>(what: &str, holds: impl Fn() -> F) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !holds().await {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The node that leads both the control plane and `shard`. No admin service
    /// is here that would forward a command from one leader to the other.
    async fn together(nodes: &[Node], shard: ShardId) -> &Node {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "never: one leader for both");
            for n in nodes.iter().filter(|n| n.store.is_shard_leader(shard)) {
                let control = n.control.raft().metrics().borrow_watched().clone();
                match control.current_leader {
                    Some(leader) if leader == control.id => return n,
                    Some(leader) => {
                        let _ = n.store.transfer_leader(shard, leader).await;
                    }
                    None => {}
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Three nodes and the namespace "ns", with a shard for each id: the range
    /// is divided at 0x10, 0x20 and so on.
    async fn cluster(shards: &[ShardId]) -> (Vec<Node>, [tempfile::TempDir; 3]) {
        cluster_that_asks(shards, &[]).await
    }

    async fn cluster_that_asks(
        shards: &[ShardId],
        asked: &[(u64, String)],
    ) -> (Vec<Node>, [tempfile::TempDir; 3]) {
        let ports = [(); 3].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let addrs = ports.map(|l| l.local_addr().unwrap().to_string());
        let peers: BTreeMap<u64, String> = (1..).zip(addrs).collect();
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let mut nodes = Vec::new();
        for (id, dir) in (1..).zip(&dirs) {
            nodes.push(node(id, &peers, dir.path(), asked).await);
        }
        eventually("a control plane", || async {
            nodes[0].control.raft().current_leader().await.is_some()
        })
        .await;
        let leader = nodes[0].control.raft().current_leader().await.unwrap();
        let first = &nodes[usize::try_from(leader).unwrap() - 1];

        let edge = |at: usize| match u8::try_from(at * 0x10).unwrap() {
            _ if at == shards.len() => [0xff; 32],
            first => std::array::from_fn(|i| if i == 0 { first } else { 0 }),
        };
        let records = shards.iter().enumerate().map(|(at, shard)| {
            crate::cluster_control::commands::ShardRecord {
                shard_id: *shard,
                range_start: edge(at),
                range_end: edge(at + 1),
                leader_node: NodeId(leader),
                members: peers.keys().map(|id| NodeId(*id)).collect(),
            }
        });
        let create = ControlCommand::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7)),
            shards: records.collect(),
            fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
        };
        first.control.submit(create).await.unwrap();
        for shard in shards {
            let everywhere = || async { nodes.iter().all(|n| n.store.has_shard(*shard)) };
            eventually("the shard on every node", everywhere).await;
            first.store.initialize_shard_async(*shard).await.unwrap();
        }
        (nodes, dirs)
    }

    /// Two splits right after each other are made on every node, and one is
    /// given up on every node.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: 3-node Raft for the control plane and the shards"]
    #[allow(clippy::too_many_lines)] // one cluster, to start it once
    async fn a_prepared_split_is_carried_through_or_given_up_everywhere() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let (source, new, next, other) = (prepared(0).source, shard(11), shard(12), shard(13));
        let (nodes, _dirs) = cluster(&[source]).await;
        let nodes = &nodes;
        let first = together(nodes, source).await;
        let leader = first.control.raft().metrics().borrow_watched().id;
        let everyone: Vec<NodeId> = (1..=3).map(NodeId).collect();

        let prepare = |new, end: [u8; 32]| PreparedSplit {
            new,
            midpoint: kiseki_log::auto_split::compute_midpoint(&[0; 32], &end).unwrap(),
            leader: NodeId(leader),
            members: everyone.clone(),
            ..prepared(0)
        };
        let split = prepare(new, [0xff; 32]);
        let answer = first.control.submit(split.prepare()).await.unwrap();
        assert!(matches!(answer, ControlResponse::SplitPrepared { .. }));
        // Not even the end of the first is awaited.
        let split = loop {
            let first = together(nodes, source).await;
            let split = prepare(next, split.midpoint);
            let answer = first.control.submit(split.prepare()).await.unwrap();
            if matches!(answer, ControlResponse::SplitPrepared { .. }) {
                break split;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        eventually("both splits on every node", || async {
            together(nodes, source).await;
            let mut made = true;
            for n in nodes {
                let log = n.store.splits(source).await.unwrap();
                made &= log.begun().is_none() && log.children().len() == 2;
                made &= n.store.is_born(new).await && n.store.is_born(next).await;
                made &= n.map.shard_count("ns") == Some(3);
                made &= n.control.state().prepared_splits().await.is_empty();
            }
            made
        })
        .await;

        // The shard's log rules a third one out before it begins.
        let first = together(nodes, source).await;
        first.store.abort_split(source, 1 << 40).await.unwrap();
        let split = prepare(other, split.midpoint);
        let answer = first.control.submit(split.prepare()).await.unwrap();
        assert!(matches!(answer, ControlResponse::SplitPrepared { .. }));
        eventually("the third split is given up on every node", || async {
            together(nodes, source).await;
            let mut over = nodes.iter().all(|n| !n.store.has_shard(other));
            for n in nodes {
                over &= n.control.state().prepared_splits().await.is_empty();
            }
            over
        })
        .await;
        assert!(nodes.iter().all(|n| n.map.shard_count("ns") == Some(3)));

        // A node that drains does not keep the control plane: the leader has
        // to see the shards' logs.
        let first = together(nodes, source).await;
        let leaving = first.control.raft().metrics().borrow_watched().id;
        let drain = ControlCommand::SetNodeDraining {
            node_id: NodeId(leaving),
            draining: true,
        };
        first.control.submit(drain).await.unwrap();
        for n in nodes {
            let audit = Arc::new(kiseki_audit::store::AuditLog::new());
            crate::drain_driver::spawn_evictor(
                Arc::clone(&n.store),
                Arc::clone(&n.control),
                audit,
                std::collections::BTreeSet::new,
            );
        }
        eventually("another node leads the control plane", || async {
            let leader = first.control.raft().current_leader().await;
            leader.is_some_and(|l| l != leaving)
        })
        .await;
        // A process that ends stops its shards; their runtimes must not end in
        // async code.
        for n in nodes {
            std::mem::forget(Arc::clone(&n.store));
        }
    }

    /// ADR-033 §3b: a split does not begin while a node has not said that it has the new shard,
    /// unless that one is away. And a leader without it lets another one lead once it is cut.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: 3-node Raft for the control plane and the shards"]
    async fn a_split_waits_for_every_node_and_a_leader_without_the_new_shard_goes() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let (source, new, next) = (prepared(0).source, shard(11), shard(12));
        // Nobody is there.
        let away = [(9, "127.0.0.1:1".to_owned())];
        let (nodes, _dirs) = cluster_that_asks(&[source], &away).await;
        let nodes = &nodes;
        let first = together(nodes, source).await;
        let leader = first.control.raft().metrics().borrow_watched().id;
        let prepare = |new, end: [u8; 32]| PreparedSplit {
            new,
            midpoint: kiseki_log::auto_split::compute_midpoint(&[0; 32], &end).unwrap(),
            leader: NodeId(leader),
            members: (1..=3).map(NodeId).collect(),
            ..prepared(0)
        };
        let split = prepare(new, [0xff; 32]);
        let answer = first.control.submit(split.prepare()).await.unwrap();
        assert!(matches!(answer, ControlResponse::SplitPrepared { .. }));
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            for n in nodes {
                let log = n.store.splits(source).await.unwrap();
                assert!(log.begun().is_none() && log.children().is_empty());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        eventually("the split on every node", || async {
            together(nodes, source).await;
            nodes.iter().all(|n| n.map.shard_count("ns") == Some(2))
        })
        .await;

        // The next one: while it waits as well, the leader loses the new shard, and the split
        // begins all the same.
        let first = together(nodes, source).await;
        let leader = first.control.raft().metrics().borrow_watched().id;
        let split = prepare(next, split.midpoint);
        let answer = first.control.submit(split.prepare()).await.unwrap();
        let ControlResponse::SplitPrepared { number } = answer else {
            panic!("{answer:?}");
        };
        eventually("the new shard on every node", || async {
            nodes.iter().all(|n| n.store.shard_leader(next).is_some())
        })
        .await;
        first.store.retire_shard(next);
        let begun = first
            .store
            .begin_split(source, number, next, split.midpoint);
        begun.await.unwrap();
        eventually(
            "a node that has the new shard leads the old one",
            || async {
                let leads = nodes[0].store.shard_leader(source);
                leads.is_some_and(|now| now != leader)
            },
        )
        .await;
        for n in nodes {
            std::mem::forget(Arc::clone(&n.store));
        }
    }

    /// `I-L12`, `I-N2`: a new shard goes to the node that leads none of the namespace. When
    /// that one drains, it goes to the one that leads fewer than the other, and not to the
    /// one with the lower id.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: 3-node Raft for the control plane and the shards"]
    async fn a_shard_goes_to_the_node_that_leads_the_fewest() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let (source, new) = (prepared(0).source, shard(20));
        let (nodes, _dirs) = cluster(&[source, shard(11), shard(12)]).await;
        let nodes = &nodes;
        let led_by = |shard: ShardId| nodes[0].store.shard_leader(shard);
        let first = together(nodes, source).await;
        let leader = first.control.raft().metrics().borrow_watched().id;
        // Of the two that lead something the lower id leads two.
        let (second, third) = (leader % 3 + 1, (leader + 1) % 3 + 1);
        let two = leader.min(second);
        for (shard, to) in [(shard(11), second), (shard(12), two)] {
            eventually("each shard is where it is wanted", || async {
                let from = led_by(shard).filter(|from| *from != to);
                if let Some(from) = from {
                    let from = &nodes[usize::try_from(from).unwrap() - 1].store;
                    let _ = from.transfer_leader(shard, to).await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                led_by(shard) == Some(to)
            })
            .await;
        }

        let split = PreparedSplit {
            new,
            midpoint: kiseki_log::auto_split::compute_midpoint(
                &[0; 32],
                &std::array::from_fn(|i| if i == 0 { 0x10 } else { 0 }),
            )
            .unwrap(),
            leader: NodeId(leader),
            members: (1..=3).map(NodeId).collect(),
            ..prepared(0)
        };
        let answer = first.control.submit(split.prepare()).await.unwrap();
        assert!(matches!(answer, ControlResponse::SplitPrepared { .. }));
        eventually("the new shard is led by who led none", || async {
            led_by(new) == Some(third)
        })
        .await;

        let drain = ControlCommand::SetNodeDraining {
            node_id: NodeId(third),
            draining: true,
        };
        first.control.submit(drain).await.unwrap();
        for n in nodes {
            let control = Some(Arc::clone(&n.control));
            crate::drain_driver::spawn(
                Arc::clone(&n.store),
                control,
                None,
                crate::drain_queue::Claims::default(),
            );
        }
        let heir = leader.max(second);
        eventually("it is led by another one", || async {
            led_by(new).is_some_and(|l| l != third)
        })
        .await;
        assert_eq!(led_by(new), Some(heir), "{two} leads two");
        assert_eq!(led_by(source), Some(leader), "it stays where it was");
        for n in nodes {
            std::mem::forget(Arc::clone(&n.store));
        }
    }

    /// The parts of a namespace are merged, one into the other and that into
    /// the next, on every node; and one merge is given up on every node.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: 3-node Raft for the control plane and the shards"]
    async fn a_prepared_merge_is_carried_through_or_given_up_everywhere() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let ids: Vec<ShardId> = (10..17).map(shard).collect();
        let (nodes, _dirs) = cluster(&ids).await;
        let nodes = &nodes;
        let merge = |lower, upper| ControlCommand::PrepareMerge {
            lower_shard_id: shard(lower),
            upper_shard_id: shard(upper),
        };
        let is_over = async |lower: ShardId, map: u32, owner: ShardOwner| {
            together(nodes, lower).await;
            let mut over = true;
            for n in nodes {
                let state = n.control.state();
                over &= state.prepared_merge(lower).await.is_none();
                over &= state.split_owner(lower).await == owner;
                over &= n.store.splits(lower).await.unwrap().begun().is_none();
                over &= n.map.shard_count("ns") == Some(map);
            }
            over
        };
        let first = together(nodes, shard(10)).await;
        let answer = first.control.submit(merge(10, 11)).await.unwrap();
        assert!(matches!(answer, ControlResponse::MergePrepared { .. }));
        eventually("the first merge on every node", || async {
            together(nodes, shard(11)).await;
            is_over(shard(10), 6, ShardOwner::Merged(shard(11))).await
        })
        .await;

        // What has left the map takes no part, though it is still led.
        let first = together(nodes, shard(11)).await;
        let driver = SplitDriver {
            store: Arc::clone(&first.store),
            control: Arc::clone(&first.control),
            registry: Arc::new(ControlRaftRegistry::new(Arc::clone(&first.control), 1)),
            audit: Arc::new(kiseki_audit::store::AuditLog::new()),
            node_id: 1,
        };
        // This node may still have to hear of a shard that another one leads.
        eventually("what has taken a part can take the next", || {
            driver.can_take(shard(12), shard(11))
        })
        .await;
        assert!(!driver.can_take(shard(12), shard(10)).await);

        // One that the shard's log has ruled out before it begins.
        let first = together(nodes, shard(12)).await;
        first.store.abort_split(shard(12), 1 << 40).await.unwrap();
        let answer = first.control.submit(merge(12, 13)).await.unwrap();
        assert!(matches!(answer, ControlResponse::MergePrepared { .. }));
        eventually("the second merge given up on every node", || async {
            is_over(shard(12), 6, ShardOwner::Mapped("ns".into())).await
        })
        .await;

        // What has taken a shard gives all of it to the next.
        let first = together(nodes, shard(11)).await;
        let answer = first.control.submit(merge(11, 12)).await.unwrap();
        assert!(matches!(answer, ControlResponse::MergePrepared { .. }));
        eventually("the third merge on every node", || async {
            together(nodes, shard(12)).await;
            is_over(shard(11), 5, ShardOwner::Merged(shard(12))).await
        })
        .await;
        for n in nodes {
            let info = LogOps::shard_health(&*n.store, shard(12)).await.unwrap();
            assert_eq!(info.range_start, [0; 32]);
            assert!(n.store.has_shard(shard(10)) && n.store.has_shard(shard(11)));
        }
        // I-L11: five shards are the fewest for three nodes.
        let first = together(nodes, shard(12)).await;
        let answer = first.control.submit(merge(12, 13)).await.unwrap();
        assert!(matches!(answer, ControlResponse::MergeRejected { .. }));
        for n in nodes {
            std::mem::forget(Arc::clone(&n.store));
        }
    }
}
