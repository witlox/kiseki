//! Records of operations leave the audit log when their time is over (`I-A8`). The group's
//! leader looks which, and the group itself decides.

use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::ledger::{Answer, Change};
use kiseki_audit::operations::ship::{NotTaken, Objects};
use kiseki_audit::raft::{AppendFromError, OpenRaftAuditStore};
use kiseki_common::ids::CompositionId;

use super::running::now_ms;

const EVERY: Duration = Duration::from_secs(60);

/// For as long as the process runs.
pub async fn watch(group: Arc<OpenRaftAuditStore>, objects: impl Objects) {
    let mut owed = Vec::new();
    loop {
        tokio::time::sleep(EVERY).await;
        if let Err(error) = round(&group, &objects, &mut owed, now_ms()).await {
            tracing::warn!(%error, "old audit records are not removed now: tried again later");
        }
    }
}

/// `owed` are the segments that no list has any more, and that are still there. If the node
/// stops they stay for good, and are bytes that nobody asks for.
async fn round(
    group: &OpenRaftAuditStore,
    objects: &impl Objects,
    owed: &mut Vec<CompositionId>,
    now_ms: u64,
) -> Result<(), NotTaken> {
    let result = remove(group, owed, now_ms).await;
    let mut stay = Vec::new();
    let mut first_error = result.err();
    for object in owed.drain(..) {
        if let Err(error) = objects.delete(object).await {
            stay.push(object);
            first_error.get_or_insert(error);
        }
    }
    *owed = stay;
    first_error.map_or(Ok(()), Err)
}

async fn remove(
    group: &OpenRaftAuditStore,
    owed: &mut Vec<CompositionId>,
    now_ms: u64,
) -> Result<(), NotTaken> {
    let removable = match group.operations(|ledger| ledger.removable(now_ms)).await {
        Ok(removable) => removable,
        Err(AppendFromError::NotLeader(_)) => return Ok(()),
        Err(AppendFromError::Unavailable) => {
            return Err(NotTaken("the audit group does not answer".into()));
        }
    };
    for remove in removable {
        match group.change_operations(Change::Remove(remove)).await {
            Ok(Answer::Removed(segments)) => {
                tracing::info!(
                    node = remove.node.0,
                    tenant = %remove.tenant.0,
                    to_ms = remove.to_ms,
                    segments = segments.len(),
                    "audit records of operations were removed: their time was over, or there was no room"
                );
                owed.extend(segments);
            }
            // Something came before it: the next round looks again.
            Ok(_) => {}
            Err(AppendFromError::NotLeader(_)) => return Ok(()),
            Err(AppendFromError::Unavailable) => {
                return Err(NotTaken("the audit group did not take it".into()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use kiseki_audit::operations::ledger::WINDOW_MS;
    use kiseki_audit::operations::ship::HandOver;

    use super::super::segments::{tests::gateway, Segments};
    use super::super::tests::{begun, file};
    use super::*;

    /// Deletes nothing while it is away.
    struct Shelf(Segments<kiseki_gateway::InMemoryGateway>, AtomicBool);

    impl Objects for Shelf {
        async fn put(&self, id: CompositionId, bytes: Vec<u8>) -> Result<(), NotTaken> {
            self.0.put(id, bytes).await
        }
        async fn settle(&self) -> Result<(), NotTaken> {
            self.0.settle().await
        }
        async fn get(&self, id: CompositionId) -> Result<Vec<u8>, NotTaken> {
            self.0.get(id).await
        }
        async fn delete(&self, id: CompositionId) -> Result<(), NotTaken> {
            if self.1.load(Ordering::Relaxed) {
                return Err(NotTaken("away".into()));
            }
            self.0.delete(id).await
        }
    }

    /// The list first, then the bytes. What could not be deleted is tried again.
    #[tokio::test]
    async fn an_old_segment_leaves_the_log_and_then_the_disk() {
        let nobody = BTreeMap::new();
        let group = OpenRaftAuditStore::new(1, &nobody, None).await.unwrap();
        let objects = Shelf(
            Segments::new(gateway(), Duration::ZERO),
            AtomicBool::new(true),
        );
        let object = file(3, 1).segments[0].object;
        objects.put(object, vec![1, 2, 3]).await.unwrap();
        // Records of 1970, and two nodes that are there: since a minute at the end.
        let now = now_ms();
        for (number, complete_to_ms) in [(1, now - 45_000), (2, now - 10_000), (3, now + 18_000)] {
            for node in [3, 4] {
                let mut next = HandOver {
                    complete_to_ms,
                    ..file(node, number)
                };
                next.segments.retain(|s| s.object == object);
                let taken = group.change_operations(Change::HandOver(next)).await;
                assert_eq!(taken.unwrap(), Answer::Done);
            }
        }
        let back = now - 45_000 + WINDOW_MS;
        let listed = || async {
            let told = group.operations(|l| l.of(begun(1).tenant)).await.unwrap();
            (told[0].segments.len(), told[0].horizon_ms)
        };
        let mut owed = Vec::new();
        round(&group, &objects, &mut owed, back - 1).await.unwrap();
        assert_eq!((listed().await, owed.len()), ((1, 0), 0));
        assert!(round(&group, &objects, &mut owed, back).await.is_err());
        assert_eq!((listed().await, &owed[..]), ((0, 2), &[object][..]));
        assert_eq!(objects.get(object).await.unwrap(), [1, 2, 3]);
        objects.1.store(false, Ordering::Relaxed);
        round(&group, &objects, &mut owed, back).await.unwrap();
        assert_eq!(owed, []);
        assert!(objects.get(object).await.is_err());
    }
}
