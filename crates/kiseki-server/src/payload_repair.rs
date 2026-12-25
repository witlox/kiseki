//! I-SF5: a node that caught up by a Raft snapshot fetches the small
//! objects' bytes that the snapshot stood for from the shard's other members.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_common::inline_store::InlineStore;
use kiseki_common::ChunkRefLocation;
use kiseki_composition::composition::{Composition, CompositionStore};
use kiseki_log::raft_shard_store::RaftShardStore;
use kiseki_log::traits::LogOps as _;

/// How often a node looks for shards whose payloads it may lack.
const TICK: Duration = Duration::from_secs(1);

/// The longest wait before a pass that could not finish is tried again.
const RETRY_MAX: Duration = Duration::from_secs(60);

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

/// One pass over `shard`. `Ok(false)`: the bytes of some objects are missing,
/// and a member that could not be asked may have them.
async fn repair(
    log: &RaftShardStore,
    rows: &Arc<CompositionStore>,
    small: &Arc<dyn InlineStore>,
    shard: ShardId,
    upto: u64,
) -> Result<bool, String> {
    fn text(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    let mut states = log.cluster_chunk_state_iter(shard).await.map_err(text)?;
    // The references of a row that came with a split are counted where it was
    // (ADR-033 §3a). One that is not hosted here says nothing.
    for split in log.shard_health(shard).await.map_err(text)?.born {
        states.extend(
            log.cluster_chunk_state_iter(split.of)
                .await
                .unwrap_or_default(),
        );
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
        missing.retain(|key, _| match store.get(key) {
            Ok(found) => found.is_none(),
            Err(e) => {
                unread = Some(text(e));
                false
            }
        });
        unread.map_or(Ok(missing), Err)
    };
    let missing = tokio::task::spawn_blocking(scan).await.map_err(text)??;
    if missing.is_empty() {
        return Ok(true);
    }
    let keys = missing.keys().copied().collect();
    let got = log.fetch_missing_payloads(shard, keys, upto).await;
    let got = got.map_err(text)?;
    let store = Arc::clone(small);
    let flushed = tokio::task::spawn_blocking(move || store.flush()).await;
    flushed.map_err(text)?.map_err(text)?;
    let lost = got.left.iter().filter(|key| missing[*key]).count();
    let fetched = missing.len() - got.left.len();
    tracing::info!(shard = %shard.0, fetched, lost, "small objects' bytes after a snapshot");
    if lost > 0 && got.nowhere {
        tracing::error!(shard = %shard.0, lost, "no member of the shard has the bytes of these small objects");
    }
    Ok(got.nowhere)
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
                match repair(&log, &rows, &small, shard, upto).await {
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
