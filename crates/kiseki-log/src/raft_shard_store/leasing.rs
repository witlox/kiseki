//! Leases on files at a shard's leader (`I-NG10`, `I-NG12`, ADR-042 §9.1): it changes them only
//! while the shard has the file, and says whether one is still good.

use std::sync::Arc;

use futures::future::BoxFuture;
use kiseki_common::ids::{SequenceNumber, ShardId};
use kiseki_proto::native_gateway_kernel::lease_acquire_on_node_allowed;
use serde::{Deserialize, Serialize};

use super::{read_index_tip, read_recovery_of, RaftShardStore};
use crate::error::LogError;
use crate::leases::{Judged, LeaseAnswer, LeaseChange, LeaseProof, LeasedFile};
use crate::raft::OpenRaftLogStore;

/// How often the leader looks again for a file whose shard was cut while it looked.
const LOOKS: usize = 3;
/// An asker names the files of one change.
const MOST_PROOFS: usize = 2;

/// Whether this shard has all these files, once the node's file table has the shard's log up to
/// that position. The log does not know the files: the server sets this.
pub type FilesHereFn = Arc<
    dyn Fn(ShardId, SequenceNumber, Vec<LeasedFile>) -> BoxFuture<'static, Result<bool, LogError>>
        + Send
        + Sync,
>;

/// What the leader of a shard is asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseCall {
    /// Get, keep or give back a lease.
    Change(LeaseChange),
    /// Would a change under these leases be taken now?
    Look(Vec<LeaseProof>),
}

impl LeaseCall {
    fn files(&self) -> Vec<LeasedFile> {
        match self {
            Self::Change(change) => vec![change.asked().file],
            Self::Look(proofs) => proofs.iter().map(|proof| proof.file).collect(),
        }
    }
}

/// The answer to a [`LeaseCall`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseSaid {
    /// Of a [`LeaseCall::Change`]. Never [`LeaseAnswer::LookAgain`].
    Is(LeaseAnswer),
    /// All of them are good.
    Good,
    /// One is not that of its file.
    Fenced {
        /// The token of the lease that the file has, 0 if none.
        current: u64,
    },
    /// The shard does not have the file, or is being merged: look for the file's shard again.
    NotHere,
    /// `I-NG14`: the node that leads the shard is being drained, and the lease would last longer
    /// than it stays.
    Draining {
        /// How long it stays.
        remaining_ms: u64,
    },
}

/// What is left of this node's time if it is being drained, in milliseconds.
pub type DrainsForFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// What a leader asks its server.
#[derive(Clone)]
pub struct LeaseHooks {
    /// Whether a shard has these files, once this node has its log up to there.
    pub files_here: FilesHereFn,
    /// See [`DrainsForFn`].
    pub drains_for: DrainsForFn,
}

/// The leader's answer.
pub(super) async fn at_leader(
    shard_id: ShardId,
    store: Arc<OpenRaftLogStore>,
    is_supervised: bool,
    hooks: Option<LeaseHooks>,
    call: LeaseCall,
) -> Result<LeaseSaid, LogError> {
    // Without a supervisor nobody would count their age.
    let hooks = hooks.filter(|_| is_supervised);
    let LeaseHooks {
        files_here,
        drains_for,
    } = hooks.ok_or(LogError::Unavailable)?;
    if let LeaseCall::Change(LeaseChange::Take(_, ttl_ms)) = &call {
        if let Some(remaining_ms) = drains_for() {
            if !lease_acquire_on_node_allowed(true, *ttl_ms, remaining_ms) {
                return Ok(LeaseSaid::Draining { remaining_ms });
            }
        }
    }
    let files = call.files();
    if files.is_empty() || files.len() > MOST_PROOFS {
        return Err(LogError::Unavailable);
    }
    for _ in 0..LOOKS {
        read_index_tip(shard_id, &store).await?;
        let Some((cut, tip)) = store.last_cut().await else {
            return Ok(LeaseSaid::NotHere);
        };
        // The cut first: a file that is here after it leaves only by the next one.
        if !files_here(shard_id, tip, files.clone()).await? {
            return Ok(LeaseSaid::NotHere);
        }
        match &call {
            LeaseCall::Change(change) => {
                let answer = match store.lease_without_change(change, cut).await {
                    Some(answer) => answer,
                    None => store.change_lease(*change, cut).await?,
                };
                if answer != LeaseAnswer::LookAgain {
                    return Ok(LeaseSaid::Is(answer));
                }
            }
            LeaseCall::Look(proofs) => match store.judge_leases(proofs, cut).await {
                Some(Judged::Fenced { current }) => return Ok(LeaseSaid::Fenced { current }),
                Some(Judged::Goes | Judged::IsThere) => return Ok(LeaseSaid::Good),
                None => {}
            },
        }
    }
    Ok(LeaseSaid::NotHere)
}

impl RaftShardStore {
    /// What the leader of a shard asks before it gives a lease. The first call wins. Without it
    /// none is given.
    pub fn set_lease_hooks(&self, hooks: LeaseHooks) {
        let _ = self.lease_hooks.set(hooks);
    }

    /// Ask the shard's leader, which may be this node.
    pub(super) async fn ask_for_lease(
        &self,
        shard_id: ShardId,
        call: LeaseCall,
    ) -> Result<LeaseSaid, LogError> {
        let store = self.get_shard(shard_id)?;
        if store.is_leader() {
            let is_supervised = read_recovery_of(&self.read_recovery, shard_id).is_some();
            let hooks = self.lease_hooks.get().cloned();
            return at_leader(shard_id, store, is_supervised, hooks, call).await;
        }
        let leader = store
            .current_leader_id()
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        let addr = self
            .peers
            .get(&leader)
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        crate::intent_sync::ask_for_lease(addr, shard_id, &call)
            .await
            .map_err(|_| LogError::LeaderUnavailable(shard_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::OperationType;
    use crate::leases::{AskedLease, Holder};
    use crate::shard::ShardConfig;
    use crate::traits::LogOps as _;
    use kiseki_common::ids::{NamespaceId, NodeId, OrgId};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use uuid::Uuid;

    const SHARD: ShardId = ShardId(Uuid::from_u128(1));
    const TTL: u64 = 30_000;

    fn asked(file: u128, id: u128, who: u8) -> AskedLease {
        AskedLease {
            id: Uuid::from_u128(id),
            file: LeasedFile::new(NamespaceId(Uuid::from_u128(1)), Uuid::from_u128(file)),
            holder: Holder {
                tenant: OrgId(Uuid::from_u128(7)),
                who: [who; 32],
            },
        }
    }

    fn proof(of: &AskedLease, token: u64) -> LeaseProof {
        LeaseProof {
            file: of.file,
            id: of.id,
            token,
        }
    }

    /// A shard that nobody leads. Its files are those with a number below 100, and `looks` counts
    /// how often somebody asked.
    fn member(looks: &Arc<AtomicU64>) -> Arc<RaftShardStore> {
        let store = RaftShardStore::new(1, BTreeMap::new(), None);
        let config = ShardConfig::default();
        store.create_shard(SHARD, OrgId(Uuid::from_u128(7)), NodeId(1), config, None);
        let looks = Arc::clone(looks);
        let files_here: FilesHereFn = Arc::new(move |shard, _, files| {
            looks.fetch_add(1, Ordering::SeqCst);
            let here = shard == SHARD && files.iter().all(|f| f.file.as_u128() < 100);
            Box::pin(async move { Ok(here) })
        });
        store.set_lease_hooks(LeaseHooks {
            files_here,
            drains_for: Arc::new(|| None),
        });
        let store = Arc::new(store);
        // Its runtime must not end in async code.
        std::mem::forget(Arc::clone(&store));
        store
    }

    /// [`member`], and this node leads.
    async fn leader(looks: &Arc<AtomicU64>) -> Arc<RaftShardStore> {
        let store = member(looks);
        store.initialize_shard(SHARD).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while store.read_index(SHARD).await.is_err() {
            assert!(std::time::Instant::now() < until, "no leader");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        store
    }

    /// As if somebody counted the ages. A shard without a listener has nobody who does.
    async fn ask(store: &RaftShardStore, call: LeaseCall) -> Result<LeaseSaid, LogError> {
        let shard = store.get_shard(SHARD).unwrap();
        at_leader(SHARD, shard, true, store.lease_hooks.get().cloned(), call).await
    }

    /// `I-NG14`: a node that is being drained gives a lease only if that is over before the
    /// node goes. Those that are there go on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_goes_gives_no_lease_that_outlasts_it() {
        let store = leader(&Arc::default()).await;
        let mut hooks = store.lease_hooks.get().cloned().unwrap();
        let left = Arc::new(AtomicU64::new(TTL - 1));
        let told = Arc::clone(&left);
        hooks.drains_for = Arc::new(move || Some(told.load(Ordering::SeqCst)));
        let ask = |call| {
            let shard = store.get_shard(SHARD).unwrap();
            at_leader(SHARD, shard, true, Some(hooks.clone()), call)
        };
        let one = asked(1, 11, 1);
        let take = LeaseCall::Change(LeaseChange::Take(one, TTL));
        let remaining_ms = TTL - 1;
        let refused = ask(take.clone()).await.unwrap();
        assert_eq!(refused, LeaseSaid::Draining { remaining_ms });

        left.store(TTL, Ordering::SeqCst);
        let holds = LeaseSaid::Is(LeaseAnswer::Holds {
            token: 1,
            ttl_ms: TTL,
        });
        assert_eq!(ask(take).await.unwrap(), holds);
        left.store(0, Ordering::SeqCst);
        let renew = LeaseCall::Change(LeaseChange::Renew(one, TTL));
        assert_eq!(ask(renew).await.unwrap(), holds);
        let look = ask(LeaseCall::Look(vec![proof(&one, 1)])).await;
        assert_eq!(look.unwrap(), LeaseSaid::Good);
    }

    async fn applied(store: &RaftShardStore) -> u64 {
        let shard = store.get_shard(SHARD).unwrap();
        shard.terms().await.applied.map_or(0, |last| last.index)
    }

    /// `I-NG10`, L1: only the shard that has the file gives a lease on it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lease_is_given_where_the_file_is() {
        let looks = Arc::default();
        let store = leader(&looks).await;
        let refused = store.lease_call(SHARD, LeaseCall::Look(vec![proof(&asked(1, 1, 1), 1)]));
        assert!(refused.await.is_err());
        let ask = |call| ask(&store, call);
        let one = asked(1, 11, 1);
        let holds = |token| LeaseSaid::Is(LeaseAnswer::Holds { token, ttl_ms: TTL });
        let take = |asked| LeaseCall::Change(LeaseChange::Take(asked, TTL));
        assert_eq!(ask(take(one)).await.unwrap(), holds(1));
        let elsewhere = ask(take(asked(100, 12, 1))).await.unwrap();
        assert_eq!(elsewhere, LeaseSaid::NotHere);
        assert_eq!(ask(take(asked(2, 13, 2))).await.unwrap(), holds(2));

        let look = |proofs| ask(LeaseCall::Look(proofs));
        assert_eq!(look(vec![proof(&one, 1)]).await.unwrap(), LeaseSaid::Good);
        let other = look(vec![proof(&one, 2)]).await.unwrap();
        assert_eq!(other, LeaseSaid::Fenced { current: 1 });
        let gone = look(vec![proof(&one, 1), proof(&asked(100, 12, 1), 1)]);
        assert_eq!(gone.await.unwrap(), LeaseSaid::NotHere);
        assert!(looks.load(Ordering::SeqCst) >= 5);
    }

    /// Who led the shard a moment ago does not know who has a lease now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_does_not_lead_says_nothing_of_leases() {
        let store = member(&Arc::default());
        let one = asked(1, 11, 1);
        let look = ask(&store, LeaseCall::Look(vec![proof(&one, 1)])).await;
        assert!(look.is_err(), "{look:?}");
        let gone = ask(&store, LeaseCall::Change(LeaseChange::Release(one))).await;
        assert!(gone.is_err(), "{gone:?}");
    }

    /// Whoever waits for the end of somebody else's lease asks again and again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_changes_nothing_is_not_in_the_log() {
        let store = leader(&Arc::default()).await;
        let ask = |change| ask(&store, LeaseCall::Change(change));
        let (one, other) = (asked(1, 11, 1), asked(1, 12, 2));
        ask(LeaseChange::Take(one, TTL)).await.unwrap();
        ask(LeaseChange::Take(asked(3, 14, 1), TTL)).await.unwrap();
        ask(LeaseChange::Release(asked(3, 14, 1))).await.unwrap();
        let before = applied(&store).await;
        for _ in 0..10 {
            let taken = ask(LeaseChange::Take(other, TTL)).await.unwrap();
            assert!(matches!(taken, LeaseSaid::Is(LeaseAnswer::Held { .. })));
            let same = ask(LeaseChange::Take(one, TTL)).await.unwrap();
            assert!(matches!(
                same,
                LeaseSaid::Is(LeaseAnswer::Holds { token: 1, .. })
            ));
            for change in [LeaseChange::Renew(other, TTL), LeaseChange::Release(other)] {
                let none = ask(change).await.unwrap();
                assert_eq!(none, LeaseSaid::Is(LeaseAnswer::NoSuch));
            }
            let again = ask(LeaseChange::Release(asked(3, 14, 1))).await.unwrap();
            assert_eq!(again, LeaseSaid::Is(LeaseAnswer::Released));
        }
        assert_eq!(applied(&store).await, before);
        ask(LeaseChange::Renew(one, TTL)).await.unwrap();
        assert_eq!(applied(&store).await, before + 1);
    }

    /// `I-NG12`: an append under a lease that somebody else has by now is refused, and says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_append_under_an_old_lease_is_refused() {
        let store = leader(&Arc::default()).await;
        let ask = |change| ask(&store, LeaseCall::Change(change));
        let (old, new) = (asked(1, 11, 1), asked(1, 12, 2));
        ask(LeaseChange::Take(old, TTL)).await.unwrap();
        let append = |n: u32, under: Vec<LeaseProof>| {
            let now = kiseki_common::time::HybridLogicalClock {
                physical_ms: crate::voter::wall_ms(),
                logical: n,
                node_id: NodeId(1),
            };
            let request = crate::traits::AppendChunkAndDeltaRequest {
                delta: crate::traits::AppendDeltaRequest {
                    shard_id: SHARD,
                    tenant_id: OrgId(Uuid::from_u128(7)),
                    operation: OperationType::Create,
                    timestamp: kiseki_common::time::DeltaTimestamp {
                        hlc: now,
                        wall: kiseki_common::time::WallTime {
                            millis_since_epoch: now.physical_ms,
                            timezone: "UTC".into(),
                        },
                        quality: kiseki_common::time::ClockQuality::Ntp,
                    },
                    hashed_key: [1; 32],
                    chunk_refs: Vec::new(),
                    payload: Vec::new(),
                    has_inline_data: false,
                },
                new_chunks: Vec::new(),
                inline_payloads: Vec::new(),
            };
            store.append_once(request, crate::intent::PerspectiveSeq(now), under)
        };
        append(1, vec![proof(&old, 1)]).await.unwrap();
        ask(LeaseChange::Release(old)).await.unwrap();
        ask(LeaseChange::Take(new, TTL)).await.unwrap();
        let late = append(2, vec![proof(&old, 1)]).await;
        assert!(
            matches!(late, Err(LogError::LeaseFenced { current: 2, .. })),
            "{late:?}"
        );
        append(3, vec![proof(&new, 2)]).await.unwrap();
        append(4, Vec::new()).await.unwrap();
    }
}
