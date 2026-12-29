//! Records of operations leave the audit log when their time is over (`I-A8`). The group's
//! leader looks which, and the group itself decides.

use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::ledger::{Answer, Change, Ledger, REMOVALS};
use kiseki_audit::operations::ship::{NotTaken, Objects};
use kiseki_audit::raft::{AppendFromError, OpenRaftAuditStore};
use kiseki_common::ids::CompositionId;

use super::running::now_ms;

const EVERY: Duration = Duration::from_secs(60);
/// So many times [`REMOVALS`] in a round at most.
const BATCHES: usize = 32;
const PAUSE: Duration = Duration::from_millis(50);

/// When the admin hears of it that nothing leaves the log.
const STILL_MS: u64 = 10 * 60_000;

/// For as long as the process runs.
pub async fn watch(
    group: Arc<OpenRaftAuditStore>,
    objects: impl Objects,
    waits: Option<prometheus::IntGauge>,
) {
    let (mut owed, mut still) = (Vec::new(), false);
    loop {
        tokio::time::sleep(EVERY).await;
        if let Err(error) = round(&group, &objects, &mut owed, now_ms()).await {
            tracing::warn!(%error, "old audit records are not removed now: tried again later");
        }
        let look = |ledger: &Ledger| ledger.stands_still(STILL_MS, now_ms());
        let is_still = group.operations(look).await.unwrap_or(false);
        if is_still && !still {
            tracing::warn!(
                "no old audit record is removed: half of the nodes or more do not hand records \
                 over. A node that was replaced has to be evicted"
            );
        }
        still = is_still;
        if let Some(waits) = &waits {
            waits.set(waits_since(&group).await);
        }
    }
}

/// In seconds since 1970: since when something waits for the receiver of a tenant's records. 0 if
/// nothing does, or if another node leads the group.
async fn waits_since(group: &OpenRaftAuditStore) -> i64 {
    let oldest = |ledger: &Ledger| ledger.waiting().iter().map(|of| of.since_ms).min();
    let oldest = group.operations(oldest).await.ok().flatten();
    oldest.map_or(0, |ms| i64::try_from(ms / 1000).unwrap_or(i64::MAX))
}

/// `owed` are the segments that no list has any more, and that are still there. If the node
/// stops they stay for good, and are bytes that nobody asks for.
async fn round(
    group: &OpenRaftAuditStore,
    objects: &impl Objects,
    owed: &mut Vec<CompositionId>,
    now_ms: u64,
) -> Result<(), NotTaken> {
    let mut first_error = None;
    for _ in 0..BATCHES {
        match remove(group, owed, now_ms).await {
            // The group has other things to do too.
            Ok(REMOVALS) => tokio::time::sleep(PAUSE).await,
            Ok(_) => break,
            Err(error) => {
                first_error = Some(error);
                break;
            }
        }
    }
    let mut stay = Vec::new();
    for object in owed.drain(..) {
        if let Err(error) = objects.delete(object).await {
            stay.push(object);
            first_error.get_or_insert(error);
        }
    }
    *owed = stay;
    first_error.map_or(Ok(()), Err)
}

/// Returns how many removals the group carried out.
async fn remove(
    group: &OpenRaftAuditStore,
    owed: &mut Vec<CompositionId>,
    now_ms: u64,
) -> Result<usize, NotTaken> {
    let removable = match group.operations(|ledger| ledger.removable(now_ms)).await {
        Ok(removable) => removable,
        Err(AppendFromError::NotLeader(_)) => return Ok(0),
        Err(AppendFromError::Unavailable) => {
            return Err(NotTaken("the audit group does not answer".into()));
        }
    };
    let mut removed = 0;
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
                removed += 1;
            }
            // Something came before it: the next round looks again.
            Ok(_) => {}
            Err(AppendFromError::NotLeader(_)) => return Ok(removed),
            Err(AppendFromError::Unavailable) => {
                return Err(NotTaken("the audit group did not take it".into()));
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use kiseki_audit::operations::ledger::WINDOW_MS;
    use kiseki_audit::operations::ship::{HandOver, Stored};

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

    /// Two nodes that have been there for a minute, of which `segments` are 3's.
    async fn with(segments: Vec<Stored>) -> (OpenRaftAuditStore, u64) {
        let nobody = BTreeMap::new();
        let group = OpenRaftAuditStore::new(1, &nobody, None).await.unwrap();
        let now = now_ms();
        for (number, complete_to_ms) in [(1, now - 45_000), (2, now - 10_000), (3, now + 18_000)] {
            for node in [3, 4] {
                let of = (number, node) == (1, 3);
                let next = HandOver {
                    complete_to_ms,
                    segments: segments.iter().filter(|_| of).copied().collect(),
                    ..file(node, number)
                };
                let taken = group.change_operations(Change::HandOver(next)).await;
                assert_eq!(taken.unwrap(), Answer::Done);
            }
        }
        (group, now - 45_000 + WINDOW_MS)
    }

    /// More than the group is asked for at a time do not wait for the next round.
    #[tokio::test]
    async fn a_round_removes_all_that_may_go() {
        let of = |n: u128| Stored {
            tenant: kiseki_common::ids::OrgId(uuid::Uuid::from_u128(n)),
            object: CompositionId(uuid::Uuid::from_u128(1000 + n)),
            ..file(3, 1).segments[0]
        };
        let many = REMOVALS * 2 + 5;
        let (group, back) = with((1..=many as u128).map(of).collect()).await;
        let objects = Shelf(
            Segments::new(gateway(), Duration::ZERO),
            AtomicBool::new(true),
        );
        let mut owed = Vec::new();
        assert!(round(&group, &objects, &mut owed, back).await.is_err());
        assert_eq!(owed.len(), many);
    }

    /// The list first, then the bytes. What could not be deleted is tried again.
    #[tokio::test]
    async fn an_old_segment_leaves_the_log_and_then_the_disk() {
        let objects = Shelf(
            Segments::new(gateway(), Duration::ZERO),
            AtomicBool::new(true),
        );
        let segment = file(3, 1).segments[0];
        let object = segment.object;
        objects.put(object, vec![1, 2, 3]).await.unwrap();
        // Records of 1970.
        let (group, back) = with(vec![segment]).await;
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
