//! Forcing out a voter although another one is missing (ADR-047 R3-13).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures::StreamExt;
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::locks::LockOrDie;

use super::{read_recovery_of, unsettled, RaftShardStore, ReadRecovery, READ_BARRIER_POLL};
use crate::error::LogError;
use crate::fence::FenceOrder;
use crate::intent::{IntentError, IntentStore, PerspectiveSeq};
use crate::intent_committer::restore_into;
use crate::raft::OpenRaftLogStore;
use crate::round::{
    all_over_by, clock_off, majority_clock, next_floor, Missing, Views, Voters, LAG_MS,
};
use crate::voter::VoterView;

/// How long a removal goes on, from the fences. It needs 35 s if all goes well.
const FORCED_MAX: Duration = Duration::from_secs(120);

/// How often the voters are asked once their clocks are far enough.
const AGAIN: Duration = Duration::from_millis(500);

/// How long one that did not answer before may take when all others have.
const GRACE: Duration = Duration::from_millis(500);

/// How long a voter may take to answer who only looks.
const LOOK_MAX: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 3_000 });

/// How long the control plane and the audit log may take.
const WORD_MAX: Duration = Duration::from_secs(60);

/// How long the membership may take to change once the floor has moved.
const LEAVE_MAX: Duration = Duration::from_secs(30);

/// The two admins' word for a removal (the control plane has it).
#[async_trait::async_trait]
pub trait Approval: Send + Sync {
    /// Whether it still holds. Also records that the removal begins now, with
    /// `missing`: from here on writes can be lost.
    async fn begins(&self, missing: &Missing) -> bool;
    /// Whether it still holds, just before what is lost is given up.
    async fn holds(&self) -> bool;
}

/// What a shard has without one of its voters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Beside {
    /// Which others are missing.
    pub missing: Missing,
    /// The term its leader leads in.
    pub term: u64,
    /// Whether those that answer are a majority.
    pub goes_on: bool,
}

/// Why a voter was not forced out.
#[derive(Debug, thiserror::Error)]
pub enum NotForced {
    /// More is missing than the admins were shown.
    #[error("other voters are missing than were shown: {0:?}")]
    OthersMissing(Missing),
    /// Those that answer are no majority: Raft itself cannot go on.
    #[error("the voters that answer are no majority")]
    NoMajority,
    /// A clock is too far off to tell which writes are over.
    #[error("the clock of node {node} is {off_ms} ms off")]
    ClockOff {
        /// The node.
        node: u64,
        /// How far, from the middle one of the others.
        off_ms: u64,
    },
    /// The voter answers: it can leave without a loss.
    #[error("the voter answers again")]
    Answers,
    /// It has sealed itself, so that nothing of it is missing. Others hold it up.
    #[error("the voter has given all it has; it can leave once these are back: {0:?}")]
    HeldUpBy(Missing),
    /// The request was refused, has ended or could not be confirmed.
    #[error("the removal is not approved any more")]
    NotApproved,
    /// What only the missing ones had may be lost, and the voter is one still, or that
    /// is not known. Trying again finishes it.
    #[error("writes may be lost, and the voter is not out for certain: {0}")]
    HalfDone(LogError),
    /// Something else, and nothing is lost. Trying again may help.
    #[error(transparent)]
    Log(#[from] LogError),
}

impl From<IntentError> for NotForced {
    fn from(e: IntentError) -> Self {
        tracing::debug!(error = %e, "forced removal");
        Self::Log(LogError::Unavailable)
    }
}

/// The nodes that did not answer in time for one shard: who looks at many shards does not
/// wait for them again.
#[derive(Default)]
pub struct Away(std::sync::Mutex<BTreeSet<u64>>);

impl Away {
    fn nodes(&self) -> std::sync::MutexGuard<'_, BTreeSet<u64>> {
        self.0.lock().lock_or_die("forced.away")
    }

    /// What `node` answers, if it does in time.
    async fn view(
        &self,
        node: u64,
        call: impl std::future::Future<Output = Result<VoterView, IntentError>>,
    ) -> Result<VoterView, IntentError> {
        let late = || IntentError::Fjall("does not answer in time".to_owned());
        if self.nodes().contains(&node) {
            return Err(late());
        }
        let answer = tokio::time::timeout(LOOK_MAX, call).await;
        answer.unwrap_or_else(|_| {
            self.nodes().insert(node);
            Err(late())
        })
    }
}

/// A shard that loses a voter, seen from its leader.
struct Forced<'a> {
    of: &'a RaftShardStore,
    shard_id: ShardId,
    store: &'a OpenRaftLogStore,
    intents: &'a dyn IntentStore,
    voters: Voters,
    term: u64,
    gone: u64,
    /// Who only looks does not wait for long.
    away: Option<&'a Away>,
}

impl RaftShardStore {
    /// Which voters of `shard_id` beside `gone` are unsure or silent; nobody is, if `gone`
    /// is no voter. If none is, `gone` can go without a loss. Leader only.
    ///
    /// Those that are `away` count as silent, and one that takes more than 3 s to answer
    /// is noted there.
    ///
    /// # Errors
    /// [`LogError`]: this node does not lead the shard, or a change of its
    /// voters is half made.
    pub async fn missing_beside(
        &self,
        shard_id: ShardId,
        gone: u64,
        away: &Away,
    ) -> Result<Beside, LogError> {
        let store = self.get_shard(shard_id)?;
        let intents = self
            .intent_store(shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        let mut forced = Forced::of(self, shard_id, &store, &*intents, gone)?;
        if !forced.voters.ids.contains(&gone) {
            return Ok(Beside {
                missing: Missing::default(),
                term: forced.term,
                goes_on: true,
            });
        }
        forced.away = Some(away);
        let views = forced.ask(None, None).await;
        forced.still_leads()?;
        Ok(Beside {
            missing: Missing::of(&forced.voters, gone, &views),
            term: forced.term,
            goes_on: forced.voters.go_on_with(views.len()),
        })
    }

    /// Remove voter `gone` of `shard_id`, which does not answer, although others
    /// are unsure or silent too, as far as they are `shown` (ADR-047 R3-13).
    /// Leader only. Acknowledged writes can be lost, those that only `gone` and
    /// the missing ones have. Takes most of a minute.
    ///
    /// To be waited for until it answers: who drops it does not learn whether writes
    /// were lost.
    ///
    /// # Errors
    /// [`NotForced`]. Unless it is [`NotForced::HalfDone`], nothing is lost by this call; an
    /// earlier one that ended so stays true whatever a later one answers.
    pub async fn force_out(
        &self,
        shard_id: ShardId,
        gone: u64,
        shown: &Missing,
        approval: &dyn Approval,
    ) -> Result<(), NotForced> {
        // Without a loss, if that can be.
        let Err(refused) = self.seal_and_remove_member(shard_id, gone).await else {
            return Ok(());
        };
        // It goes without a loss as soon as the others acknowledge.
        if matches!(refused, LogError::ShardBusy { reason, .. } if reason == super::STILL_SEALED) {
            return Err(refused.into());
        }
        let store = self.get_shard(shard_id)?;
        let recovery = read_recovery_of(&self.read_recovery, shard_id);
        let (Some(recovery), Some(intents)) = (recovery, self.intent_store(shard_id)) else {
            return Err(refused.into());
        };
        let forced = Forced::of(self, shard_id, &store, &*intents, gone)?;
        if !forced.voters.ids.contains(&gone) || gone == self.node_id {
            return Err(refused.into());
        }
        store.members_may_change().await?;
        let _removal = recovery.remove(gone).ok_or(LogError::Unavailable)?;

        let views = forced.ask(None, None).await;
        let missing = Missing::of(&forced.voters, gone, &views);
        if recovery.gave_its_view(gone, forced.term) {
            return Err(NotForced::HeldUpBy(missing));
        }
        forced.no_more_missing(&views, shown)?;
        if !forced.voters.go_on_with(views.len()) {
            return Err(NotForced::NoMajority);
        }
        clocks_agree(&views)?;
        let word = tokio::time::timeout(WORD_MAX, approval.begins(&missing));
        if !matches!(word.await, Ok(true)) {
            return Err(NotForced::NotApproved);
        }
        let _excuse = recovery.excuse(missing.silent.iter().copied().chain([gone]).collect());
        let here: BTreeSet<u64> = views.keys().map(|n| n.0).collect();
        forced.fence(&recovery, &here).await?;
        let floor = tokio::time::timeout(FORCED_MAX, forced.floor(&here, shown));
        let floor = floor.await.map_err(|_| LogError::Unavailable)??;

        if let Some(addr) = self.peers.get(&gone) {
            let stamp = recovery.fence_stamp(forced.term);
            if let Ok(view) = crate::intent_sync::seal_and_gather(addr, shard_id, stamp).await {
                recovery.keep_view(gone, stamp, view);
                return Err(NotForced::Answers);
            }
        }
        // A split or merge may have begun meanwhile: it would hold the voter here.
        store.members_may_change().await?;
        let word = tokio::time::timeout(WORD_MAX, approval.holds());
        if !matches!(word.await, Ok(true)) {
            return Err(NotForced::NotApproved);
        }
        forced.still_leads()?;
        let gone = tokio::time::timeout(LEAVE_MAX, forced.give_up(floor));
        let gone = gone.await.unwrap_or(Err(LogError::Unavailable));
        gone.map_err(NotForced::HalfDone)
    }
}

impl<'a> Forced<'a> {
    fn of(
        of: &'a RaftShardStore,
        shard_id: ShardId,
        store: &'a OpenRaftLogStore,
        intents: &'a dyn IntentStore,
        gone: u64,
    ) -> Result<Self, LogError> {
        let voters = store.voters();
        if voters.joint {
            return Err(LogError::Unavailable);
        }
        let term = store.leading_term();
        Ok(Self {
            of,
            shard_id,
            store,
            intents,
            voters,
            term: term.ok_or(LogError::LeaderUnavailable(shard_id))?,
            gone,
            away: None,
        })
    }

    /// The leader, its term and the voters are the same.
    fn still_leads(&self) -> Result<(), LogError> {
        if self.store.leading_term() != Some(self.term) {
            return Err(LogError::LeaderUnavailable(self.shard_id));
        }
        if self.store.voters() != self.voters {
            return Err(LogError::Unavailable);
        }
        Ok(())
    }

    /// The leader, its term and who votes are the same. Answers the entry that says who
    /// votes now.
    fn same_voters(&self) -> Result<u64, LogError> {
        if self.store.leading_term() != Some(self.term) {
            return Err(LogError::LeaderUnavailable(self.shard_id));
        }
        let now = self.store.voters();
        if now.joint || now.ids != self.voters.ids {
            return Err(LogError::Unavailable);
        }
        Ok(now.index)
    }

    /// Move the floor, by which what only the missing ones have is lost, and take the
    /// voter out.
    async fn give_up(&self, floor: PerspectiveSeq) -> Result<(), LogError> {
        let store = self.store;
        loop {
            // A new learner is another entry, with the same voters.
            let index = self.same_voters()?;
            store.settle_floor(floor, index).await?;
            if store.terms().await.floor >= Some(floor) {
                break;
            }
            tokio::time::sleep(AGAIN).await;
        }
        loop {
            self.same_voters()?;
            match store.remove_member(self.gone).await {
                // A split has just begun, or a learner is being added.
                Err(e) if self.same_voters().is_ok() => {
                    tracing::info!(shard_id = %self.shard_id.0, error = %e, "forced removal: the voter is not out yet");
                    tokio::time::sleep(AGAIN).await;
                }
                removed => return removed,
            }
        }
    }

    /// Nothing is missing that the admins were not `shown`. One that was complete a
    /// moment ago may have lost its writes since.
    fn no_more_missing(&self, views: &Views, shown: &Missing) -> Result<(), NotForced> {
        let missing = Missing::of(&self.voters, self.gone, views);
        if missing.is_within(shown) {
            Ok(())
        } else {
            Err(NotForced::OthersMissing(missing))
        }
    }

    /// The views of all voters that answer, but not of the one that goes. Once all that
    /// are `here` have answered, the others have a moment left.
    async fn ask(&self, promise: Option<PerspectiveSeq>, here: Option<&BTreeSet<u64>>) -> Views {
        let others = self.voters.ids.iter().copied().filter(|n| *n != self.gone);
        let views = others.map(|node| async move {
            let view = if node == self.of.node_id {
                self.intents.view(promise).await
            } else {
                let addr = self.of.peers.get(&node)?;
                let call = crate::intent_sync::fetch_view(addr, self.shard_id, promise);
                match self.away {
                    Some(away) => away.view(node, call).await,
                    None => call.await,
                }
            };
            let failed = |e: &IntentError| {
                tracing::info!(shard_id = %self.shard_id.0, node, error = %e, "forced removal: a voter does not answer");
            };
            Some((NodeId(node), view.inspect_err(failed).ok()?))
        });
        let mut views: futures::stream::FuturesUnordered<_> = views.collect();
        let mut answered = Views::new();
        loop {
            let all_here = here.is_some_and(|here| covers(&answered, here));
            let next = views.next();
            let next = if all_here {
                tokio::time::timeout(GRACE, next).await.unwrap_or(None)
            } else {
                next.await
            };
            let Some(view) = next else { return answered };
            answered.extend(view);
        }
    }

    /// Every voter that is `here` fences the one that goes, or none counts.
    async fn fence(
        &self,
        recovery: &ReadRecovery,
        here: &BTreeSet<u64>,
    ) -> Result<(), IntentError> {
        let order = FenceOrder {
            node: self.gone,
            stamp: recovery.fence_stamp(self.term),
            fenced: true,
        };
        self.of
            .fence_at(self.shard_id, self.intents, here, order)
            .await
    }

    /// Wait until no write that the voter that goes may have acknowledged can be
    /// above the floor, bring in what those that are `here` hold, and answer the
    /// floor. The log has everything of theirs up to it then.
    async fn floor(
        &self,
        here: &BTreeSet<u64>,
        shown: &Missing,
    ) -> Result<PerspectiveSeq, NotForced> {
        // After the fences: what was acknowledged with it before is below.
        let views = loop {
            let views = self.ask(None, Some(here)).await;
            if covers(&views, here) {
                break views;
            }
            self.still_leads()?;
            tokio::time::sleep(AGAIN).await;
        };
        self.no_more_missing(&views, shown)?;
        clocks_agree(&views)?;
        let over = all_over_by(&views);
        let mut clocks = clocks(&views);
        // At once: until the end, whoever has it could lose it.
        restore(self.intents, &unsettled(views, self.store).await)?;
        loop {
            self.still_leads()?;
            let next = next_floor(&clocks, &self.voters.ids, None, None);
            let next = next.filter(|floor| floor.0.physical_ms >= over);
            let Some(floor) = next else {
                let reached = majority_clock(&clocks, &self.voters.ids);
                let left = (over + LAG_MS).saturating_sub(reached.unwrap_or(0));
                // Not longer: a clock can be corrected meanwhile.
                let nap = Duration::from_millis(left).clamp(AGAIN, Duration::from_secs(5));
                tokio::time::sleep(nap).await;
                clocks = self::clocks(&self.ask(None, Some(here)).await);
                continue;
            };
            // In full: a silent voter that is back, however slow, may have the only copy.
            let views = self.ask(Some(floor), None).await;
            let promised = |v: &VoterView| v.promise >= Some(floor);
            if !covers(&views, here) || !views.values().all(promised) {
                tokio::time::sleep(AGAIN).await;
                continue;
            }
            self.no_more_missing(&views, shown)?;
            self.bring_in(unsettled(views, self.store).await, floor)
                .await?;
            return Ok(floor);
        }
    }

    /// Put what these views hold into the log, and wait until everything of it up
    /// to `floor` is there.
    async fn bring_in(&self, views: Views, floor: PerspectiveSeq) -> Result<(), NotForced> {
        restore(self.intents, &views)?;
        let mut open = BTreeSet::new();
        for view in views.values() {
            let seqs = view.pending.iter().map(|i| i.perspective_seq);
            open.extend(seqs.filter(|seq| *seq <= floor));
        }
        loop {
            self.store
                .with_settled(|log| open.retain(|seq| !log.covers(*seq)))
                .await;
            if open.is_empty() {
                return Ok(());
            }
            self.still_leads()?;
            tokio::time::sleep(READ_BARRIER_POLL).await;
        }
    }
}

fn restore(intents: &dyn IntentStore, views: &Views) -> Result<(), IntentError> {
    let pending = views.values().map(|view| &view.pending);
    pending
        .into_iter()
        .try_for_each(|pending| restore_into(intents, pending).map(drop))
}

/// Whether all that are `here` are among those that answered.
fn covers(views: &Views, here: &BTreeSet<u64>) -> bool {
    here.iter().all(|n| views.contains_key(&NodeId(*n)))
}

fn clocks_agree(views: &Views) -> Result<(), NotForced> {
    clock_off(views).map_or(Ok(()), |(node, off_ms)| {
        Err(NotForced::ClockOff { node, off_ms })
    })
}

fn clocks(views: &Views) -> BTreeMap<NodeId, u64> {
    views.iter().map(|(n, v)| (*n, v.wall_ms)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node that swallows packets costs whoever looks at many shards one wait, not one
    /// for each of them.
    #[tokio::test]
    async fn a_node_that_is_away_is_waited_for_once() {
        let away = Away::default();
        let silent = std::future::pending::<Result<VoterView, IntentError>>;
        assert!(away.view(4, silent()).await.is_err());

        let asked = std::sync::atomic::AtomicBool::new(false);
        let again = async {
            asked.store(true, std::sync::atomic::Ordering::Relaxed);
            silent().await
        };
        assert!(away.view(4, again).await.is_err());
        assert!(!asked.into_inner(), "it was asked again");
        assert!(!away.nodes().contains(&5), "another node is asked");
    }
}
