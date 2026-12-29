//! Read pins at a shard's leader (`I-V4`, ADR-060): it makes and releases them, counts their
//! age, and confirms to the nodes which are there.

use std::sync::Arc;
use std::time::Instant;

use kiseki_common::ids::{OrgId, ShardId};

use super::{
    leader_read_barrier, read_index_tip, read_recovery_of, FloorRounds, RaftShardStore,
    ReadRecovery,
};
use crate::error::LogError;
use crate::intent::IntentStore;
use crate::pins::{PinAnswer, PinCall, PinId, AGE_EVERY};
use crate::raft::OpenRaftLogStore;

/// The leader's answer.
pub(super) async fn at_leader(
    shard_id: ShardId,
    store: Arc<OpenRaftLogStore>,
    intents: Arc<dyn IntentStore>,
    recovery: Option<Arc<ReadRecovery>>,
    call: PinCall,
) -> Result<PinAnswer, LogError> {
    // Without a supervisor nobody would count their age.
    let recovery = recovery.ok_or(LogError::Unavailable)?;
    match call {
        PinCall::Make(asked) => {
            let desk = Arc::clone(store.pin_desk());
            let made = desk.ask(asked, move |asked| async move {
                // Every write that was acknowledged before is in the log.
                leader_read_barrier(shard_id, &store, intents.as_ref(), Some(&recovery)).await?;
                store.make_pins(asked).await
            });
            Ok(PinAnswer::Made(made.await?))
        }
        PinCall::Release { tenant, id } => {
            end_pin(shard_id, &store, (tenant, id)).await?;
            Ok(PinAnswer::Released)
        }
        PinCall::Look => {
            read_index_tip(shard_id, &store).await?;
            let there = store.pins().await;
            Ok(PinAnswer::There(there.iter().map(|p| p.asked.id).collect()))
        }
    }
}

/// The pin ends, if the tenant has it. Whoever asks for the end of what is not there writes
/// nothing to the log.
async fn end_pin(
    shard_id: ShardId,
    store: &Arc<OpenRaftLogStore>,
    pin: (OrgId, PinId),
) -> Result<(), LogError> {
    read_index_tip(shard_id, store).await?;
    if !store.has_pin(&pin).await {
        // Whoever asked for it may have gone away while it was made.
        store.pin_desk().settled().await;
        if !store.has_pin(&pin).await {
            return Ok(());
        }
    }
    let to = Arc::clone(store);
    let ended = store.release_desk().ask(pin, move |which| async move {
        let of_each = vec![(); which.len()];
        to.release_pins(which).await.map(|()| of_each)
    });
    ended.await
}

impl RaftShardStore {
    /// Ask the shard's leader, which may be this node.
    pub(super) async fn ask_for_pins(
        &self,
        shard_id: ShardId,
        call: PinCall,
    ) -> Result<PinAnswer, LogError> {
        let store = self.get_shard(shard_id)?;
        if store.is_leader() {
            let intents = self
                .intent_store(shard_id)
                .ok_or(LogError::ShardNotFound(shard_id))?;
            let recovery = read_recovery_of(&self.read_recovery, shard_id);
            return at_leader(shard_id, store, intents, recovery, call).await;
        }
        let leader = store
            .current_leader_id()
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        let addr = self
            .peers
            .get(&leader)
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        crate::intent_sync::fetch_pins(addr, shard_id, &call)
            .await
            .map_err(|_| LogError::LeaderUnavailable(shard_id))
    }
}

/// The leader's clock for the pins or the leases of a shard.
#[derive(Default)]
pub(super) struct AgeClock(Option<(u64, Instant)>);

impl AgeClock {
    /// How much to add after the addition number `last`, if it is time for it. `None` in
    /// `last`: there is nothing to count. It counts from when it sees an addition applied,
    /// so it never counts more than has passed.
    fn look(&mut self, last: Option<u64>, now: Instant) -> Option<(u64, u64)> {
        let Some(last) = last else {
            self.0 = None;
            return None;
        };
        let since = match self.0 {
            Some((seen, since)) if seen == last => since,
            _ => {
                self.0 = Some((last, now));
                return None;
            }
        };
        let passed = now.saturating_duration_since(since);
        let ms = u64::try_from(passed.as_millis()).unwrap_or(u64::MAX);
        (passed >= AGE_EVERY).then_some((last, ms))
    }
}

impl FloorRounds {
    /// Leader, every tick: the pins get older.
    pub(super) async fn age_pins(&mut self, store: &Arc<OpenRaftLogStore>) {
        let last = store.pins_counting().await;
        let Some((after, ms)) = self.pin_clock.look(last, Instant::now()) else {
            return;
        };
        let store = Arc::clone(store);
        self.propose(async move {
            if let Err(error) = store.age_pins(after, ms).await {
                tracing::debug!(%error, "the read pins did not get older; trying again");
            }
        });
    }

    /// The same for the leases.
    pub(super) async fn age_leases(&mut self, store: &Arc<OpenRaftLogStore>) {
        let last = store.leases_counting().await;
        let Some((after, ms)) = self.lease_clock.look(last, Instant::now()) else {
            return;
        };
        let store = Arc::clone(store);
        self.propose(async move {
            if let Err(error) = store.age_leases(after, ms).await {
                tracing::debug!(%error, "the leases did not get older; trying again");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pins::AskedPin;
    use kiseki_common::ids::NamespaceId;
    use std::collections::BTreeMap;
    use std::time::Duration;
    use uuid::Uuid;

    /// A shard of one node that leads it.
    async fn leader(n: u128) -> (ShardId, OrgId, Arc<OpenRaftLogStore>) {
        let shard = ShardId(Uuid::from_u128(n));
        let tenant = OrgId(Uuid::from_u128(7));
        let peers = BTreeMap::from([(1, format!("localhost:{}", 9468 + n))]);
        let store = OpenRaftLogStore::new(1, shard, tenant, &peers, None, None).await;
        let store = Arc::new(store.unwrap());
        store.initialize_membership(&peers).await.unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while read_index_tip(shard, &store).await.is_err() {
            assert!(Instant::now() < until, "no leader");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (shard, tenant, store)
    }

    /// Whoever may see a namespace can ask as often as they like.
    #[tokio::test(flavor = "multi_thread")]
    async fn releases_do_not_fill_the_log() {
        let (shard, tenant, store) = leader(3).await;
        let ids = || (1..=20).map(Uuid::from_u128);
        let asked = ids().map(|id| AskedPin {
            id,
            tenant,
            namespace: NamespaceId(Uuid::from_u128(1)),
            ttl_ms: 60_000,
        });
        store.make_pins(asked.collect()).await.unwrap();
        let end = |tenant, ids: Vec<Uuid>| {
            let all = ids.into_iter().map(|id| {
                let store = Arc::clone(&store);
                async move { end_pin(shard, &store, (tenant, id)).await.unwrap() }
            });
            futures::future::join_all(all)
        };

        // Of the state itself: openraft's metrics come later.
        let applied = || async { store.terms().await.applied.map_or(0, |last| last.index) };
        let before = applied().await;
        end(OrgId(Uuid::from_u128(8)), ids().collect()).await;
        end(tenant, (100..200).map(Uuid::from_u128).collect()).await;
        assert_eq!(applied().await, before);
        assert_eq!(store.pins().await.len(), 20);
        end(tenant, ids().collect()).await;
        assert_eq!(store.pins().await.len(), 0);
        let entries = applied().await - before;
        assert!(entries <= 3, "{entries} entries for 20 releases");
    }

    /// Who asked for it went away while it was made, and releases it at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pin_that_is_being_made_is_released_too() {
        let (shard, tenant, store) = leader(4).await;
        let id = Uuid::from_u128(1);
        let asked = AskedPin {
            id,
            tenant,
            namespace: NamespaceId(Uuid::from_u128(1)),
            ttl_ms: 60_000,
        };
        let to = Arc::clone(&store);
        let slow = store.pin_desk().ask(asked, move |asked| async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            to.make_pins(asked).await
        });
        let gone = tokio::time::timeout(Duration::from_millis(100), slow).await;
        assert!(gone.is_err());
        end_pin(shard, &store, (tenant, id)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(store.pins().await, []);
    }

    #[test]
    fn it_counts_what_has_passed_since_the_last_addition() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut clock = AgeClock::default();
        assert_eq!(clock.look(Some(3), at(0)), None);
        assert_eq!(clock.look(Some(3), at(4)), None);
        assert_eq!(clock.look(Some(3), at(5)), Some((3, 5000)));
        // It is not in the log yet, and gets no second time by that.
        assert_eq!(clock.look(Some(3), at(7)), Some((3, 7000)));
        // Now it is, or another one is.
        assert_eq!(clock.look(Some(4), at(8)), None);
        assert_eq!(clock.look(Some(4), at(13)), Some((4, 5000)));
        // There was nothing to count for an hour.
        assert_eq!(clock.look(None, at(14)), None);
        assert_eq!(clock.look(Some(4), at(3600)), None);
        assert_eq!(clock.look(Some(4), at(3604)), None);
    }
}
