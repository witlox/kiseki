//! What a node does all the time for the records of its operations.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::group::Asked;
use kiseki_audit::operations::merge;
use kiseki_audit::operations::writer::{Pace, Writer};
use kiseki_common::ids::NodeId;
use kiseki_gateway::ops::GatewayOps;
use tokio::task::JoinHandle;

use super::segments::Segments;
use super::ToTheLeader;

/// Records in memory at a time: about 100 MB if every one names an identity.
const ROOM: usize = 1 << 18;
/// Sixteen files of ten seconds are to be merged after three minutes.
const MERGE_EVERY: Duration = Duration::from_secs(60);

/// The tasks: the spool's writer, and the one that merges segments.
#[derive(Debug)]
pub struct Running {
    writer: Writer,
    merging: JoinHandle<()>,
}

fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX))
}

impl Running {
    /// Open the spool below `data_dir`, and begin.
    ///
    /// # Errors
    /// The disk's.
    pub fn start<G: GatewayOps + 'static>(
        data_dir: &Path,
        way: ToTheLeader,
        gateway: &Arc<G>,
        flush: Duration,
    ) -> std::io::Result<Self> {
        let segments = || Segments::new(Arc::clone(gateway), flush);
        let node = NodeId(way.node);
        let dir = data_dir.join("audit-spool");
        std::fs::create_dir_all(&dir)?;
        // The spool syncs what is in its directory, and not that it is there.
        std::fs::File::open(data_dir)?.sync_all()?;
        let to = (Asked(way.clone()), segments());
        let writer = Writer::start(node, &dir, ROOM, Pace::default(), to, now_ms)?;
        let (list, objects) = (Asked(way), segments());
        let merging = tokio::spawn(async move {
            loop {
                tokio::time::sleep(MERGE_EVERY).await;
                if let Err(error) = merge::round(node, &list, &objects).await {
                    tracing::warn!(%error, "audit segments are not merged now: tried again later");
                }
            }
        });
        Ok(Self { writer, merging })
    }

    /// Where requests leave their records. The next slice of `I-NG7` asks for it.
    #[cfg(test)]
    #[must_use]
    pub fn recorder(&self) -> &Arc<kiseki_audit::operations::recorder::Recorder> {
        &self.writer.recorder
    }

    /// Before the process ends. No request begins after this.
    pub async fn stop(self) {
        // What it leaves behind is an object that no list has, or a list that is long.
        self.merging.abort();
        self.writer.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kiseki_audit::operations::recorder::{Ended, Need, Request};
    use kiseki_audit::operations::segment::Segment;
    use kiseki_audit::operations::ship::Objects as _;
    use kiseki_audit::operations::{Operation, Outcome, Surface, Who};
    use kiseki_audit::raft::OpenRaftAuditStore;
    use kiseki_common::ids::OrgId;

    use super::super::segments::tests::gateway;
    use super::*;
    use crate::audit_forward::GrpcForwardTransport;

    const LONG: Duration = Duration::from_secs(10);

    /// From a request to what an auditor finds, over a stop and a start.
    #[tokio::test]
    async fn a_record_gets_into_a_segment_that_the_group_lists() {
        let dir = tempfile::tempdir().unwrap();
        let alone = BTreeMap::new();
        let group = OpenRaftAuditStore::new(1, &alone, None);
        let group = Arc::new(group.await.unwrap());
        let others = GrpcForwardTransport::plaintext(Vec::new(), "node-1".to_owned());
        let way = ToTheLeader {
            group: Arc::clone(&group),
            node: 1,
            others: Arc::new(others.unwrap()),
        };
        let gateway = gateway();
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        for operation in [Operation::Write, Operation::Delete] {
            let node = Running::start(dir.path(), way.clone(), &gateway, Duration::ZERO).unwrap();
            let request = Request {
                surface: Surface::S3,
                operation,
                tenant,
                who: Who {
                    principal: Arc::from("somebody"),
                    identity: None,
                },
                workflow: None,
            };
            let place = node.recorder().place(request, Need::First, LONG).await;
            place.unwrap().fill(Ended::with(Outcome::Done));
            node.stop().await;
        }
        let told = group.operations(|ledger| ledger.of(tenant)).await.unwrap();
        let mut found = Vec::new();
        assert_eq!((told[0].begun.len(), told[0].missing_ms.len()), (0, 0));
        for stored in &told[0].segments {
            let bytes = Segments::new(Arc::clone(&gateway), Duration::ZERO)
                .get(stored.object)
                .await;
            let segment = Segment::decode(bytes.unwrap().into()).unwrap();
            let records = segment.records(tenant).unwrap();
            found.extend(records.iter().map(|r| (r.operation, r.outcome)));
        }
        let both = |o| [(o, Outcome::Begun), (o, Outcome::Done)];
        let all = [both(Operation::Write), both(Operation::Delete)].concat();
        assert_eq!(found, all);
    }
}
