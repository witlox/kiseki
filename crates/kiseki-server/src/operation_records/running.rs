//! What a node does all the time for the records of its operations.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::group::Asked;
use kiseki_audit::operations::merge;
use kiseki_audit::operations::writer::{Pace, Writer};
use kiseki_common::ids::NodeId;
use kiseki_gateway::ops::GatewayOps;
use tokio::task::JoinHandle;

use super::ages::Ages;
use super::room::{Disks, Gauges, Telling};
use super::segments::Segments;
use super::ToTheLeader;
use crate::cluster_control::current::Current;
use crate::cluster_control::OpenRaftControlStore;

/// Records in memory at a time: about 100 MB if every one names an identity.
const ROOM: usize = 1 << 18;
/// Sixteen files of ten seconds are to be merged after three minutes.
const MERGE_EVERY: Duration = Duration::from_secs(60);

/// Where the spool is in the data directory.
pub(super) const SPOOL: &str = "audit-spool";
const REPORT_EVERY: Duration = Duration::from_secs(5);

/// The tasks: the spool's writer, and the one that merges segments.
#[derive(Debug)]
pub struct Running {
    writer: Writer,
    merging: JoinHandle<()>,
    /// Only where there is a control plane, which takes nodes out.
    closing: Option<JoinHandle<()>>,
    removing: JoinHandle<()>,
    /// Only where there is a control plane, which says to whom HIPAA applies.
    aging: Option<JoinHandle<()>>,
    telling: JoinHandle<()>,
}

pub(crate) fn now_ms() -> u64 {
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
        control: Option<(Arc<OpenRaftControlStore>, Arc<Current>)>,
        (disks, gauges): (Disks, Option<Gauges>),
    ) -> std::io::Result<Self> {
        let segments = || Segments::new(Arc::clone(gateway), flush);
        let node = NodeId(way.node);
        let dir = data_dir.join(SPOOL);
        std::fs::create_dir_all(&dir)?;
        // The spool syncs what is in its directory, and not that it is there.
        std::fs::File::open(data_dir)?.sync_all()?;
        let to = (Asked(way.clone()), segments());
        let of_spool = disks.clone();
        let of_spool = Box::new(move || of_spool.of_spool());
        let writer = Writer::start(node, &dir, ROOM, Pace::default(), to, of_spool, now_ms)?;
        let ages = gauges.as_ref().map(|gauges| gauges.ages.clone());
        let ages = control
            .as_ref()
            .map(|(_, copy)| Ages::new(Arc::clone(copy), ages));
        let aging = ages.map(|ages| tokio::spawn(ages.watch(Arc::clone(&way.group))));
        let closing = control.map(|(control, _)| {
            let group = Arc::clone(&way.group);
            tokio::spawn(super::gone::watch(group, segments(), control))
        });
        let waits = gauges.as_ref().map(|gauges| gauges.waits.clone());
        let removing = super::removing::watch(Arc::clone(&way.group), segments(), waits);
        let removing = tokio::spawn(removing);
        let telling = Telling {
            way: way.clone(),
            disks,
            recorder: Arc::clone(&writer.recorder),
            gauges,
        };
        let telling = tokio::spawn(telling.run());
        let (list, objects) = (Asked(way), segments());
        let merging = tokio::spawn(async move {
            loop {
                tokio::time::sleep(MERGE_EVERY).await;
                if let Err(error) = merge::round(node, &list, &objects).await {
                    tracing::warn!(%error, "audit segments are not merged now: tried again later");
                }
            }
        });
        Ok(Self {
            writer,
            merging,
            closing,
            removing,
            aging,
            telling,
        })
    }

    /// Where requests leave their records.
    #[must_use]
    pub fn recorder(&self) -> &Arc<kiseki_audit::operations::recorder::Recorder> {
        &self.writer.recorder
    }

    /// Keep the two metrics up to date for as long as the process runs.
    pub fn report(&self, metrics: &crate::metrics::KisekiMetrics) {
        let (recorder, taken_ms) = (self.recorder().clone(), self.writer.taken_ms.clone());
        let refused = metrics.audit_operations_refused_total.clone();
        let taken = metrics.audit_records_taken_timestamp.clone();
        tokio::spawn(async move {
            loop {
                refused.inc_by(recorder.refused().saturating_sub(refused.get()));
                let seconds = taken_ms.load(Ordering::Relaxed) / 1000;
                taken.set(i64::try_from(seconds).unwrap_or(i64::MAX));
                tokio::time::sleep(REPORT_EVERY).await;
            }
        });
    }

    /// Before the process ends. No request begins after this.
    pub async fn stop(self) {
        // What it leaves behind is an object that no list has, or a list that is long.
        self.merging.abort();
        // The next leader does it.
        self.closing.inspect(JoinHandle::abort);
        self.removing.abort();
        self.aging.inspect(JoinHandle::abort);
        self.telling.abort();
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
    use kiseki_common::cluster_nodes::ClusterNodes;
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
        let others = GrpcForwardTransport::plaintext(ClusterNodes::default(), "node-1".to_owned());
        let way = ToTheLeader {
            group: Arc::clone(&group),
            node: 1,
            others: Arc::new(others.unwrap()),
        };
        let gateway = gateway();
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        let chunks = kiseki_chunk::arc_async(kiseki_chunk::ChunkStore::new());
        let disks = Disks::new(chunks, dir.path(), 1 << 40, 300, false);
        for operation in [Operation::Write, Operation::Delete] {
            let node = Running::start(
                dir.path(),
                way.clone(),
                &gateway,
                Duration::ZERO,
                None,
                (disks.clone(), None),
            );
            let node = node.unwrap();
            let request = Request {
                surface: Surface::S3,
                operation,
                tenant,
                who: Who {
                    principal: Arc::from("somebody"),
                    identity: None,
                },
                workflow: None,
                token: None,
            };
            let place = node.recorder().place(request, Need::First, LONG).await;
            place.unwrap().fill(Ended::with(Outcome::Done));
            let metrics = crate::metrics::KisekiMetrics::new();
            node.report(&metrics);
            tokio::task::yield_now().await;
            let taken = metrics.audit_records_taken_timestamp.get();
            assert!(taken > 1_700_000_000, "{taken}");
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
