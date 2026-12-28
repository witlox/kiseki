//! A node that was taken out of the cluster hands nothing over any more. The audit group's
//! leader says so in its place, which is a gap, and frees what the group held for it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::ledger::{Answer, Change};
use kiseki_audit::operations::ship::{close, NotTaken, Objects};
use kiseki_audit::raft::{AppendFromError, OpenRaftAuditStore};
use kiseki_common::ids::NodeId;

use super::running::now_ms;
use crate::cluster_control::OpenRaftControlStore;

/// How often it is looked who was taken out.
const EVERY: Duration = Duration::from_secs(5);
/// A node that is taken out stops within seconds, and hands over what it has before that.
const STOPS_WITHIN_MS: u64 = 60_000;

/// For as long as the process runs. The nodes that were taken out are those of this node's
/// copy of the control plane.
pub async fn watch(
    group: Arc<OpenRaftAuditStore>,
    objects: impl Objects,
    control: Arc<OpenRaftControlStore>,
) {
    let mut seen = BTreeMap::new();
    loop {
        tokio::time::sleep(EVERY).await;
        let out: Vec<NodeId> = control.state().evicted_nodes().await.into_iter().collect();
        if let Err(error) = round(&group, &objects, &out, &mut seen, now_ms()).await {
            tracing::warn!(
                %error,
                "the audit log does not say yet what is missing of a node that was taken out"
            );
        }
    }
}

/// `seen` is when this node first saw it of whom.
async fn round(
    group: &OpenRaftAuditStore,
    objects: &impl Objects,
    out: &[NodeId],
    seen: &mut BTreeMap<u64, u64>,
    now_ms: u64,
) -> Result<(), NotTaken> {
    for node in out.iter().copied() {
        let since = *seen.entry(node.0).or_insert(now_ms);
        if now_ms < since.saturating_add(STOPS_WITHIN_MS) {
            continue;
        }
        let remains = match group.operations(|ledger| ledger.remains(node)).await {
            Ok(Some(remains)) => remains,
            Ok(None) => continue,
            Err(AppendFromError::NotLeader(_)) => return Ok(()),
            Err(AppendFromError::Unavailable) => {
                return Err(NotTaken("the audit group does not answer".into()));
            }
        };
        let (gone, bytes) = close(node, &remains, since, now_ms);
        let missing = gone.missing_ms;
        let stored = !bytes.is_empty();
        for (id, bytes) in bytes {
            objects.put(id, bytes).await?;
        }
        if stored {
            objects.settle().await?;
        }
        match group.change_operations(Change::Gone(gone)).await {
            Ok(Answer::Done) => tracing::warn!(
                node = node.0,
                ?missing,
                "a node that was taken out hands over no more records of operations"
            ),
            // It was heard of meanwhile: the next round looks again.
            Ok(_) | Err(AppendFromError::NotLeader(_)) => {}
            Err(AppendFromError::Unavailable) => {
                return Err(NotTaken("the audit group did not take it".into()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kiseki_audit::operations::ledger::Told;
    use kiseki_common::ids::CompositionId;

    use super::super::segments::{tests::gateway, Segments};
    use super::super::tests::{begun, file};
    use super::*;

    const OUT: [NodeId; 1] = [NodeId(3)];

    async fn alone() -> OpenRaftAuditStore {
        let nobody = BTreeMap::new();
        let group = OpenRaftAuditStore::new(1, &nobody, None);
        group.await.unwrap()
    }

    fn segments() -> Segments<kiseki_gateway::InMemoryGateway> {
        Segments::new(gateway(), Duration::ZERO)
    }

    async fn told(group: &OpenRaftAuditStore) -> Vec<Told> {
        let told = group.operations(|ledger| ledger.of(begun(1).tenant)).await;
        told.unwrap()
    }

    /// Of each node its gaps, and how many segments and begun records.
    async fn known(group: &OpenRaftAuditStore) -> Vec<(Vec<(u64, u64)>, usize, usize)> {
        let told = told(group).await;
        let told = told.into_iter();
        told.map(|t| (t.missing_ms, t.segments.len(), t.begun.len()))
            .collect()
    }

    /// Node 3 has handed over all until 10, and has begun something since.
    #[tokio::test]
    async fn the_log_says_what_is_missing_of_a_node_that_was_taken_out() {
        let (group, segments) = (alone().await, segments());
        for change in [
            Change::HandOver(file(3, 1)),
            Change::Begun {
                node: OUT[0],
                spool: uuid::Uuid::from_u128(3),
                records: vec![begun(9)],
            },
        ] {
            assert_ne!(
                group.change_operations(change).await.unwrap(),
                Answer::NotNow
            );
        }
        let before = known(&group).await;
        let mut seen = BTreeMap::new();
        // It has a minute to hand over what it has.
        for now in [100_000, 100_000 + STOPS_WITHIN_MS - 1] {
            round(&group, &segments, &OUT, &mut seen, now)
                .await
                .unwrap();
            assert_eq!(known(&group).await, before);
        }
        let now = 100_000 + STOPS_WITHIN_MS;
        for _ in 0..2 {
            round(&group, &segments, &OUT, &mut seen, now)
                .await
                .unwrap();
            assert_eq!(known(&group).await, [(vec![(10, now)], before[0].1 + 1, 0)]);
        }
        let stored = *told(&group).await[0].segments.last().unwrap();
        let bytes = segments.get(stored.object).await.unwrap();
        let there = kiseki_audit::operations::segment::Segment::decode(bytes.into()).unwrap();
        let there: Vec<u64> = there
            .records(begun(1).tenant)
            .unwrap()
            .iter()
            .map(|r| r.sequence)
            .collect();
        assert_eq!(there, [9]);
    }

    /// The group is told when the segments are there, and not before.
    #[tokio::test]
    async fn without_a_place_for_the_segments_nothing_is_said() {
        let group = alone().await;
        let change = Change::Begun {
            node: OUT[0],
            spool: uuid::Uuid::from_u128(3),
            records: vec![begun(9)],
        };
        group.change_operations(change).await.unwrap();
        let before = known(&group).await;
        let mut seen = BTreeMap::from([(3, 0)]);
        let told = round(&group, &Away, &OUT, &mut seen, STOPS_WITHIN_MS).await;
        assert!(told.is_err());
        assert_eq!(known(&group).await, before);
    }

    struct Away;

    impl Objects for Away {
        async fn put(&self, _: CompositionId, _: Vec<u8>) -> Result<(), NotTaken> {
            Err(NotTaken("away".into()))
        }
        async fn settle(&self) -> Result<(), NotTaken> {
            Ok(())
        }
        async fn get(&self, _: CompositionId) -> Result<Vec<u8>, NotTaken> {
            Err(NotTaken("away".into()))
        }
        async fn delete(&self, _: CompositionId) -> Result<(), NotTaken> {
            Ok(())
        }
    }
}
