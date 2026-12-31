//! I-SF5: a node that caught up by a Raft snapshot fetches the small
//! objects' bytes that the snapshot stood for from the shard's other members.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_chunk_cluster::reclaim::all_caught_up;
use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_common::inline_store::{InlineKey, InlineStore};
use kiseki_common::ChunkRefLocation;
use kiseki_composition::composition::{Composition, CompositionStore};
use kiseki_log::raft_shard_store::RaftShardStore;
use kiseki_log::traits::LogOps as _;

use crate::small_reclaim::rows_caught_up;

/// How often a node looks for shards whose payloads it may lack.
const TICK: Duration = Duration::from_secs(1);

/// The longest wait before a pass that could not finish is tried again.
const RETRY_MAX: Duration = Duration::from_secs(60);

/// So long a node waits for a member that does not answer, if another one says that it has all. After
/// that the node counts again: it may be what the silent one waits for to be replaced.
const SILENT_MAX: Duration = Duration::from_secs(3600);

/// The chunks of `rows` that a small object may have: `true` if no other copy
/// is known, `false` if the shard's records say that the chunk store has the
/// content too. That copy can go while the small object lives, because small
/// objects are not counted there. Chunks in a slab are left out.
fn small_chunks(
    rows: &[Composition],
    in_chunk_store: &HashSet<(OrgId, ChunkId)>,
) -> HashMap<[u8; 32], bool> {
    let mut small = HashMap::new();
    for row in rows {
        for (i, chunk) in row.chunks.iter().enumerate() {
            if matches!(row.location_for(i), ChunkRefLocation::Cold { .. }) {
                continue;
            }
            let id = chunk.chunk_id;
            let only = !in_chunk_store.contains(&(row.tenant_id, id));
            *small.entry(id.0).or_insert(false) |= only;
        }
    }
    small
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The chunks of the shard's rows whose bytes are not in `small`, as [`small_chunks`] has them.
async fn missing_here(
    log: &RaftShardStore,
    rows: &Arc<CompositionStore>,
    small: &Arc<dyn InlineStore>,
    shard: ShardId,
) -> Result<HashMap<[u8; 32], bool>, String> {
    let mut states = log.cluster_chunk_state_iter(shard).await.map_err(text)?;
    // The references of a row that came with a split are counted where it was
    // (ADR-033 §3a). One that is not hosted here says nothing.
    for split in log.shard_health(shard).await.map_err(text)?.born {
        // While a merge hands the counts over, both shards have them.
        let mut counted_in = Some(split.of);
        while let Some(of) = counted_in {
            let rows = log.cluster_chunk_state_iter(of).await;
            states.extend(rows.unwrap_or_default());
            counted_in = log.counts_went_to(of).await.unwrap_or_default();
        }
    }
    let in_chunk_store: HashSet<_> = states
        .into_iter()
        .filter(|(_, _, state)| !state.tombstoned)
        .map(|(tenant, chunk, _)| (tenant, chunk))
        .collect();
    let (rows, store) = (Arc::clone(rows), Arc::clone(small));
    let scan = move || -> Result<HashMap<[u8; 32], bool>, String> {
        let base = rows.with_storage_locked(|s| s.export_shard_base(shard));
        let mut missing = small_chunks(&base.map_err(text)?.compositions, &in_chunk_store);
        let mut unread = None;
        missing.retain(|key, _| match store.get(&InlineKey::Object(*key)) {
            Ok(found) => found.is_none(),
            Err(e) => {
                unread = Some(text(e));
                false
            }
        });
        unread.map_or(Ok(missing), Err)
    };
    tokio::task::spawn_blocking(scan).await.map_err(text)?
}

/// One pass over `shard`. `Ok(false)`: the bytes of some objects are missing,
/// and a member that could not be asked may have them. `waited` tells of those
/// whether they have been silent for [`SILENT_MAX`].
async fn repair(
    log: &RaftShardStore,
    rows: &Arc<CompositionStore>,
    small: &Arc<dyn InlineStore>,
    shard: ShardId,
    upto: u64,
    waited: impl FnOnce(&BTreeSet<String>) -> bool,
) -> Result<bool, String> {
    let missing = missing_here(log, rows, small, shard).await?;
    if missing.is_empty() {
        return Ok(true);
    }
    let keys = missing.keys().copied().collect();
    let got = log.fetch_missing_payloads(shard, keys, upto).await;
    let got = got.map_err(text)?;
    let store = Arc::clone(small);
    let flushed = tokio::task::spawn_blocking(move || store.flush()).await;
    flushed.map_err(text)?.map_err(text)?;
    let fetched = missing.len() - got.left.len();
    let waited = waited(&got.silent);
    let all_answered = has_asked_enough(got.silent.is_empty(), got.nowhere, waited);
    let settled = |lost| is_settled(got.left.is_empty(), got.nowhere, all_answered, lost);
    let mut left = got.left.clone();
    left.retain(|key| missing[key]);
    if !left.is_empty() && got.nowhere {
        // The members free what no row needs (I-SF6), and this node may not have heard yet that
        // the object is deleted.
        all_caught_up(log, vec![shard]).await.map_err(text)?;
        rows_caught_up(log, rows, shard).await?;
        let still = missing_here(log, rows, small, shard).await?;
        left.retain(|key| still.contains_key(key));
    }
    let lost = left.len();
    tracing::info!(shard = %shard.0, fetched, lost, "small objects' bytes from other members");
    if lost > 0 && all_answered {
        tracing::error!(shard = %shard.0, lost, silent = ?got.silent, "no member of the shard that answers has the bytes of these small objects");
    }
    Ok(settled(lost))
}

/// Since when which members of a shard have not answered about its mark.
#[derive(Default)]
struct Silence(HashMap<ShardId, (u64, BTreeSet<String>, Instant)>);

impl Silence {
    /// Whether all of `silent` have been so for [`SILENT_MAX`], each time that they were asked about
    /// the mark `upto`. One that was heard meanwhile, or another mark, begins it again.
    fn is_long(
        &mut self,
        (shard, upto): (ShardId, u64),
        silent: &BTreeSet<String>,
        now: Instant,
    ) -> bool {
        if silent.is_empty() {
            self.0.remove(&shard);
            return false;
        }
        let known = self.0.entry(shard).or_insert((upto, silent.clone(), now));
        if known.0 != upto || !silent.is_subset(&known.1) {
            known.2 = now;
        }
        (known.0, known.1) = (upto, silent.clone());
        now.duration_since(known.2) >= SILENT_MAX
    }
}

/// Whether no more answers are waited for. For [`SILENT_MAX`] one that is silent is waited for, and
/// after that only if no other says that it has all (`nowhere`).
fn has_asked_enough(all_answered: bool, nowhere: bool, waited: bool) -> bool {
    all_answered || (nowhere && waited)
}

/// Whether asking again would bring nothing. I-SF5: until then this node does not count as one
/// that has the shard's data. `lost` are those that no member sent and that a row still names: a
/// member that did not answer may have them, whatever the others say.
fn is_settled(got_all: bool, nowhere: bool, all_answered: bool, lost: usize) -> bool {
    got_all || all_answered || (nowhere && lost == 0)
}

/// Whether this node has the rows of every delta up to `upto`. Rows still to
/// come may need payloads too, so a pass before that would settle too early.
/// The log's own tip says nothing about it: the mark is there before the
/// snapshot it is for. Only a mark that could not be read ends at the tip.
async fn has_rows_upto(
    log: &RaftShardStore,
    rows: &CompositionStore,
    shard: ShardId,
    upto: u64,
) -> bool {
    let upto = match (upto, log.shard_health(shard).await) {
        (u64::MAX, Ok(health)) => health.tip.0,
        _ => upto,
    };
    rows.with_storage_locked(|s| s.last_applied_seq(shard))
        .is_ok_and(|applied| applied.0 >= upto)
}

/// Repair every shard of this node that has a payload mark, for as long as
/// the server runs.
pub(crate) fn spawn(
    log: Arc<RaftShardStore>,
    rows: Arc<CompositionStore>,
    small: Arc<dyn InlineStore>,
) {
    tokio::spawn(async move {
        let mut retry: HashMap<ShardId, (Instant, Duration)> = HashMap::new();
        let mut silence = Silence::default();
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            for shard in log.shard_ids() {
                let Some(upto) = log.payloads_owed(shard) else {
                    continue;
                };
                if retry
                    .get(&shard)
                    .is_some_and(|(at, _)| Instant::now() < *at)
                    || !has_rows_upto(&log, &rows, shard, upto).await
                {
                    continue;
                }
                let waited = |silent: &_| silence.is_long((shard, upto), silent, Instant::now());
                let repaired = repair(&log, &rows, &small, shard, upto, waited).await;
                if !matches!(repaired, Ok(false)) {
                    // Settled, or it is not known who would have answered.
                    silence.0.remove(&shard);
                }
                match repaired {
                    Ok(true) => {
                        retry.remove(&shard);
                        if let Err(e) = log.payloads_settled(shard, upto) {
                            tracing::warn!(shard = %shard.0, error = %e, "payload mark stays");
                        }
                    }
                    other => {
                        let wait = retry
                            .get(&shard)
                            .map_or(TICK, |(_, w)| (*w * 2).min(RETRY_MAX));
                        retry.insert(shard, (Instant::now() + wait, wait));
                        tracing::warn!(shard = %shard.0, ?other, ?wait, "payload repair did not finish");
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `I-SF5`.
    #[test]
    fn what_is_lost_is_settled_only_when_all_have_answered() {
        assert!(is_settled(true, true, false, 0), "nothing was left");
        assert!(is_settled(false, true, true, 3), "nobody has them");
        assert!(is_settled(false, true, false, 0), "no row names them now");
        assert!(!is_settled(false, true, false, 1), "one was silent");
        assert!(!is_settled(false, false, false, 0), "and none has all");
    }

    /// `I-SF5`. A dead member can only be replaced once this one counts.
    #[test]
    fn a_silent_member_is_waited_for_but_not_for_ever() {
        assert!(has_asked_enough(true, false, false));
        assert!(!has_asked_enough(false, true, false));
        assert!(has_asked_enough(false, true, true));
        assert!(!has_asked_enough(false, false, true), "nobody has all");
    }

    /// What counts is how long the same ones have been silent, not how long the repair takes.
    #[test]
    fn an_hour_of_silence_is_an_hour_of_the_same_silence() {
        let shard = ShardId(uuid::Uuid::from_u128(4));
        let of = |names: &[&str]| {
            names
                .iter()
                .map(|n| (*n).to_owned())
                .collect::<BTreeSet<_>>()
        };
        let (none, a, b, both) = (of(&[]), of(&["a"]), of(&["b"]), of(&["a", "b"]));
        let start = Instant::now();
        let after = |minutes: u64| start + Duration::from_secs(60 * minutes);
        let mut silence = Silence::default();
        let mut ask = |upto, who, minutes| silence.is_long((shard, upto), who, after(minutes));
        assert!(!ask(9, &both, 0));
        assert!(!ask(9, &a, 59));
        assert!(ask(9, &a, 60), "a was silent all the time");
        assert!(!ask(9, &b, 61), "b was heard at 60");
        assert!(ask(9, &b, 121));
        assert!(!ask(9, &none, 122));
        assert!(!ask(9, &b, 123), "all had answered");
        assert!(ask(9, &b, 183));
        assert!(!ask(10, &b, 184), "another snapshot");
    }

    /// The mark is on disk before the snapshot moves the shard's tip. A pass in
    /// between has seen none of the snapshot's rows.
    #[test]
    fn no_pass_runs_before_the_rows_that_the_mark_is_for() {
        let shard = ShardId(uuid::Uuid::from_u128(4));
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let log = RaftShardStore::new(1, std::collections::BTreeMap::new(), None);
        let node = kiseki_common::ids::NodeId(1);
        log.create_shard(
            shard,
            tenant,
            node,
            kiseki_log::shard::ShardConfig::default(),
            None,
        );
        let rows = CompositionStore::new();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ready = |upto| runtime.block_on(has_rows_upto(&log, &rows, shard, upto));
        assert!(!ready(500), "tip and rows are both at 0");
        assert!(ready(0));
        assert!(ready(u64::MAX), "a mark that could not be read");
    }

    #[test]
    fn a_copy_in_the_chunk_store_does_not_stand_in_for_a_small_object() {
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let chunk = |n: u8| ChunkId([n; 32]);
        let row = |tenant, chunks: &[u8]| Composition {
            id: kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(2)),
            tenant_id: tenant,
            namespace_id: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(3)),
            shard_id: ShardId(uuid::Uuid::from_u128(4)),
            chunks: chunks
                .iter()
                .map(|n| kiseki_common::ids::ChunkRef::new(chunk(*n), Vec::new()))
                .collect(),
            version: 1,
            size: 1,
            has_inline_data: false,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: kiseki_composition::node::Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        };
        let mut packed = row(tenant, &[3, 4]);
        packed.chunk_locations = vec![
            ChunkRefLocation::Cold {
                pool_name: String::new(),
                slab_id: kiseki_common::SlabId(uuid::Uuid::from_u128(5)),
                offset_in_slab: 0,
                length: 1,
            },
            ChunkRefLocation::Hot {
                pool_name: String::new(),
            },
        ];
        // Another tenant's reference to chunk 1 says nothing about this one,
        // and one to chunk 2 does not mean that it stays.
        let other = OrgId(uuid::Uuid::from_u128(9));
        let stored = HashSet::from([(tenant, chunk(2)), (other, chunk(1))]);
        let small = small_chunks(&[row(tenant, &[1, 2]), packed], &stored);
        let want = [(chunk(1).0, true), (chunk(2).0, false), (chunk(4).0, true)];
        assert_eq!(small, HashMap::from(want));
    }
}
