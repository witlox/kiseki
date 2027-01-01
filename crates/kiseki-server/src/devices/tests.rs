#![allow(clippy::unwrap_used)]

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};

use kiseki_audit::error::AuditError;
use kiseki_audit::event::AuditEvent;
use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
use kiseki_block::{file::FileBackedDevice, DeviceBackend};
use kiseki_chunk::store::AUDIT_SEGMENTS;
use kiseki_chunk::{PersistentChunkStore, ReclaimFence, SyncBridge};
use kiseki_chunk_cluster::{FabricAvailabilityOracle, FabricRepairer, UnderReplicationPolicy};
use kiseki_common::ids::{ChunkId, ChunkRef, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_crypto::envelope::Envelope;
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps as _};
use kiseki_log::RaftShardStore;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::storage_admin_service_server::StorageAdminService as _;
use tonic::{Code, Request};

use super::*;
use crate::storage_admin::StorageAdminGrpc;

const MIB: usize = 1 << 20;
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));

/// The audit log, which can refuse.
#[derive(Default)]
struct Trail {
    log: AuditLog,
    refuses: AtomicBool,
}

impl Trail {
    fn lines(&self) -> Vec<String> {
        let all = self.log.query(&AuditQuery {
            tenant_id: None,
            from: SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        all.iter().map(|e| e.description.to_string()).collect()
    }
}

impl AuditOps for Trail {
    fn append(&self, event: AuditEvent) {
        self.log.append(event);
    }
    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        self.log.query(q)
    }
    fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        self.log.tip(tenant_id)
    }
    fn total_events(&self) -> usize {
        self.log.total_events()
    }
    fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        self.log.tenant_export(tenant_id)
    }
    fn append_committed<'a>(
        &'a self,
        event: AuditEvent,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), AuditError>> + Send + 'a>> {
        let refuses = self.refuses.load(Ordering::SeqCst);
        if !refuses {
            self.log.append(event);
        }
        let done = if refuses {
            Err(AuditError::Unavailable)
        } else {
            Ok(())
        };
        Box::pin(std::future::ready(done))
    }
}

/// A node with two devices of 64 MiB and one shard.
struct There {
    dir: tempfile::TempDir,
    trail: Arc<Trail>,
    chunks: Arc<dyn AsyncChunkOps>,
    fence: Arc<ReclaimFence>,
    devices: Arc<Devices>,
    admin: StorageAdminGrpc,
    worker: tokio::task::JoinHandle<()>,
    orphan_after: Duration,
}

fn chunk(n: u8, bytes: usize) -> Envelope {
    Envelope {
        ciphertext: vec![n; bytes],
        auth_tag: [0xAA; 16],
        nonce: [0xBB; 12],
        system_epoch: KeyEpoch(1),
        tenant_epoch: None,
        tenant_wrapped_material: None,
        chunk_id: ChunkId([n; 32]),
    }
}

const DAY: Duration = Duration::from_secs(86_400);

fn with_a_shard() -> Arc<RaftShardStore> {
    let log = RaftShardStore::new(1, std::collections::BTreeMap::new(), None);
    let config = kiseki_log::ShardConfig::default();
    log.create_shard(SHARD, OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
    log.initialize_shard(SHARD).unwrap();
    let log = Arc::new(log);
    // Its runtime must not end in async code.
    std::mem::forget(Arc::clone(&log));
    log
}

/// The devices are the files `a` and `b`, as far as they are `names`. Without a log the node
/// has no shard yet, and cannot tell what is used.
fn node(
    dir: tempfile::TempDir,
    trail: Arc<Trail>,
    log: Option<Arc<RaftShardStore>>,
    names: &[&str],
    orphan_after: Duration,
) -> There {
    let mut paths = HashMap::new();
    let open = |name: &&str| {
        let path = dir.path().join(name);
        let device = FileBackedDevice::open(&path).map_err(|e| e.to_string())?;
        paths.insert(device.device_id(), path);
        Ok(Arc::new(device) as Arc<dyn DeviceBackend>)
    };
    let opened = names.iter().map(open).collect();
    let store =
        PersistentChunkStore::from_devices(opened, &dir.path().join("chunks/meta")).unwrap();
    let fence = Arc::new(ReclaimFence::open_without_holds());
    let store = SyncBridge::new(store).with_reclaim_fence(Arc::clone(&fence));
    let evacuator = store.evacuator();
    let chunks: Arc<dyn AsyncChunkOps> = Arc::new(store);
    let known: kiseki_chunk_cluster::ShardSource = match &log {
        Some(_) => Arc::new(|| vec![SHARD]),
        None => Arc::new(Vec::new),
    };
    let any = || Arc::new(kiseki_log::MemShardStore::new()) as Arc<dyn kiseki_log::traits::LogOps>;
    let scrub = ScrubScheduler::new(
        log.map_or_else(any, |log| log),
        Arc::clone(&chunks),
        Arc::new(FabricAvailabilityOracle::new(&[]).with_local(1, Arc::clone(&chunks))),
        Arc::new(FabricRepairer::new(&[])),
        known,
        UnderReplicationPolicy {
            target_copies: 1,
            min_acks: 1,
        },
    );
    let around = Around {
        node: 1,
        paths,
        data_dir: dir.path().to_owned(),
        chunks: Arc::clone(&chunks),
        audit: Arc::clone(&trail) as Arc<dyn AuditOps + Send + Sync>,
        tuning: TuningStore::in_memory(),
        scrub: Arc::new(scrub),
        orphan_after,
    };
    let devices = Devices::new(evacuator, around);
    let admin = StorageAdminGrpc::for_tests()
        .with_chunk_store(Arc::clone(&chunks))
        .with_audit(Arc::clone(&trail) as Arc<dyn AuditOps + Send + Sync>)
        .with_devices(Arc::clone(&devices));
    let worker = tokio::spawn(Arc::clone(&devices).run());
    There {
        dir,
        trail,
        chunks,
        fence,
        devices,
        admin,
        worker,
        orphan_after,
    }
}

impl There {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            FileBackedDevice::init(&dir.path().join(name), 64 * MIB as u64).unwrap();
        }
        let there = node(dir, Arc::default(), Some(with_a_shard()), &["a", "b"], DAY);
        for n in 1..=8 {
            let stored = there.chunks.write_chunk(chunk(n, 3 * MIB), "p").await;
            assert!(stored.unwrap());
        }
        there
    }

    /// The next start, with these devices.
    async fn restarted(self, log: Option<Arc<RaftShardStore>>, names: &[&str]) -> Self {
        self.worker.abort();
        let _ = self.worker.await;
        drop((self.chunks, self.devices, self.admin));
        let (dir, trail) = (self.dir, self.trail);
        node(dir, trail, log, names, self.orphan_after)
    }

    /// What has more on it, and what has less.
    fn device(&self) -> String {
        let all = self.devices.all().into_iter();
        let used = all.max_by_key(|d| d.usage.as_ref().map_or(0, |u| u.used_bytes));
        written(&used.unwrap().place.device_id)
    }

    async fn get(&self, device_id: &str) -> pb::DeviceInfo {
        let device_id = device_id.to_owned();
        let ask = Request::new(pb::GetDeviceRequest { device_id });
        self.admin.get_device(ask).await.unwrap().into_inner()
    }

    async fn all_told(&self) -> Vec<pb::DeviceInfo> {
        let ids = self.devices.all().into_iter();
        let ids = ids.map(|s| written(&s.place.device_id));
        futures::future::join_all(ids.map(|id| async move { self.get(&id).await })).await
    }

    async fn evacuate(&self, device_id: &str) -> Result<String, tonic::Status> {
        let ask = pb::EvacuateDeviceRequest {
            device_id: device_id.to_owned(),
            throughput_mb_s: 500,
        };
        let begun = self.admin.evacuate_device(Request::new(ask)).await?;
        Ok(begun.into_inner().evacuation_id)
    }

    async fn remove(&self, device_id: &str) -> Result<pb::RemoveDeviceResponse, tonic::Status> {
        let device_id = device_id.to_owned();
        let ask = Request::new(pb::RemoveDeviceRequest { device_id });
        Ok(self.admin.remove_device(ask).await?.into_inner())
    }

    async fn until(&self, device_id: &str, is: impl Fn(&pb::DeviceInfo) -> bool) -> pb::DeviceInfo {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let told = self.get(device_id).await;
            if is(&told) {
                return told;
            }
            assert!(Instant::now() < until, "{told:?}");
            // What it waits for is not waited for here.
            self.devices.changed.notify_one();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn all_there(&self) {
        for n in 1..=8 {
            let read = self.chunks.read_chunk(&ChunkId([n; 32]), None).await;
            assert_eq!(read.unwrap().ciphertext, vec![n; 3 * MIB]);
        }
    }
}

/// I-D5 and I-D2: a device with data is not taken out, an emptied one is, and each step is
/// in the audit log first.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_is_taken_out_when_it_is_empty_and_not_before() {
    let there = There::new().await;
    let device = there.device();
    let full = there.get(&device).await;
    assert_eq!(full.state, "healthy");
    assert!(full.records > 0 && full.record_bytes > 0, "{full:?}");
    assert!(full.path.starts_with(there.dir.path().to_str().unwrap()));
    let refused = there.remove(&device).await.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("evacuate it first"), "{refused}");
    there.all_there().await;

    assert_eq!(there.evacuate(&device).await.unwrap(), device);
    let empty = there.until(&device, |d| d.state == "removed").await;
    assert_eq!((empty.records, empty.record_bytes), (0, 0));
    there.all_there().await;
    let taken = there.remove(&device).await.unwrap();
    assert_eq!((taken.node_id, &taken.path), (1, &full.path));
    // It is a file.
    assert!(
        !taken.can_be_pulled && !taken.beside.is_empty(),
        "{taken:?}"
    );
    assert_eq!(there.remove(&device).await.unwrap(), taken);

    let name = format!("device {device}: ");
    let lines = there.trail.lines();
    let of_it = lines.iter().map(|line| line.strip_prefix(&name).unwrap());
    let steps: Vec<_> = of_it.collect();
    assert!(steps[1].starts_with("to be taken out of the machine: refused: "));
    let mut steps = steps;
    steps.remove(1);
    let out = "to be taken out of the machine";
    let empty = "Evacuating -> Removed (nothing is on it)";
    let wanted = [
        format!("{out}: requested"),
        "Healthy -> Evacuating: requested".to_owned(),
        "Healthy -> Evacuating: applied".to_owned(),
        format!("{empty}: requested"),
        format!("{empty}: applied"),
        format!("{out}: requested"),
        format!("{out}: applied"),
        format!("{out}: requested"),
        format!("{out}: applied"),
    ];
    assert_eq!(steps, wanted);

    // Without it nothing is missing at the next start.
    std::fs::remove_file(&full.path).unwrap();
    let left = if full.path.ends_with('a') { "b" } else { "a" };
    let there = there.restarted(Some(with_a_shard()), &[left]).await;
    there.all_there().await;
    assert_eq!(there.get(&device).await.state, "removed");
}

/// D2: without the audit log no device is given up, and an evacuation does not begin.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_audit_log_a_device_is_not_given_up() {
    let there = There::new().await;
    let device = there.device();
    there.trail.refuses.store(true, Ordering::SeqCst);
    assert!(there.evacuate(&device).await.is_err());
    assert_eq!(there.get(&device).await.state, "healthy");

    let id = uuid::Uuid::parse_str(&device).unwrap().into_bytes();
    there.devices.evacuate(id, 500).await.unwrap();
    let waits = |d: &pb::DeviceInfo| {
        let now = d.evacuation.as_ref();
        now.is_some_and(|now| now.problem.contains("audit log"))
    };
    let told = there.until(&device, waits).await;
    assert_eq!((told.state.as_str(), told.records), ("evacuating", 0));
    assert!(there.remove(&device).await.is_err());

    there.trail.refuses.store(false, Ordering::SeqCst);
    there.until(&device, |d| d.state == "removed").await;
}

/// An evacuation goes on after a restart, and one that is cancelled does not.
#[tokio::test(flavor = "multi_thread")]
async fn an_evacuation_outlives_the_node_and_can_be_cancelled() {
    let there = There::new().await;
    let device = there.device();
    let id = uuid::Uuid::parse_str(&device).unwrap().into_bytes();
    let mut params = there.devices.around.tuning.get().await;
    let usual = params.rebalance_rate_mb_s;
    params.rebalance_rate_mb_s = 0;
    there.devices.around.tuning.set(params).await.unwrap();
    there.devices.evacuate(id, 0).await.unwrap();
    let waits = |d: &pb::DeviceInfo| {
        let now = d.evacuation.as_ref();
        now.is_some_and(|now| now.problem.contains("rebalance_rate_mb_s"))
    };
    assert!(there.until(&device, waits).await.records > 0);

    let cancel = pb::CancelEvacuationRequest {
        evacuation_id: device.clone(),
    };
    let cancelled = there.admin.cancel_evacuation(Request::new(cancel)).await;
    cancelled.unwrap();
    assert_eq!(there.get(&device).await.state, "healthy");
    params.rebalance_rate_mb_s = usual;
    there.devices.around.tuning.set(params).await.unwrap();
    there.devices.changed.notify_one();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let told = there.get(&device).await;
    assert!(told.state == "healthy" && told.records > 0, "{told:?}");

    // The node ends before the worker has done anything.
    there.worker.abort();
    there.devices.evacuate(id, 0).await.unwrap();
    assert!(there.get(&device).await.records > 0);
    let there = there.restarted(Some(with_a_shard()), &["a", "b"]).await;
    there.until(&device, |d| d.state == "removed").await;
    there.all_there().await;
}

/// The row of `id` asks for a whole copy on node 1.
async fn asked_for(log: &RaftShardStore, id: ChunkId) {
    let delta = AppendDeltaRequest {
        shard_id: SHARD,
        tenant_id: OrgId(uuid::Uuid::nil()),
        operation: OperationType::Create,
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        hashed_key: id.0,
        chunk_refs: vec![ChunkRef::new(id, Vec::new())],
        payload: Vec::new(),
        has_inline_data: false,
    };
    let row = NewChunkMeta {
        chunk_id: id.0,
        placement: vec![1],
        original_len: 3 * MIB as u64,
    };
    let request = AppendChunkAndDeltaRequest {
        delta,
        new_chunks: vec![row],
        inline_payloads: Vec::new(),
    };
    // The shard was made a moment ago, and its group may not have a leader yet.
    let began = std::time::Instant::now();
    while let Err(e) = log.append_chunk_and_delta(request.clone()).await {
        let is_late = began.elapsed() > Duration::from_secs(10);
        assert!(
            matches!(e, LogError::LeaderUnavailable(_)) && !is_late,
            "{e}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What waits for repair, is lost, is held, and is not asked for.
fn unreadable(d: &pb::DeviceInfo) -> [u64; 4] {
    let of = |e: &pb::EvacuationProgress| [e.waits_for_repair, e.lost, e.held, e.not_asked_for];
    d.evacuation.as_ref().map_or([0; 4], of)
}

/// D7: of a device that is gone, what no row asks for stays: it may belong to an upload that
/// is not over. It goes when it is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_missing_device_had_stays_until_it_is_stored_again_or_deleted() {
    let there = There::new().await;
    let device = there.device();
    let had = there.get(&device).await.records;
    let gone = there.get(&device).await.path;
    let left = if gone.ends_with('a') { "b" } else { "a" };

    let there = there.restarted(None, &[left, "gone"]).await;
    let failed = there.get(&device).await;
    assert_eq!((failed.state.as_str(), &failed.path), ("failed", &gone));
    there.evacuate(&device).await.unwrap();
    let waits = |d: &pb::DeviceInfo| {
        let now = d.evacuation.as_ref();
        now.is_some_and(|now| now.problem.contains("in use"))
    };
    assert_eq!(there.until(&device, waits).await.records, had);
    let mut lost = Vec::new();
    for id in (1..=8).map(|n| ChunkId([n; 32])) {
        if there.chunks.read_chunk(&id, None).await.is_err() {
            lost.push(id);
        }
    }
    assert_eq!(lost.len() as u64, had);

    let log = with_a_shard();
    asked_for(&log, lost[0]).await;
    let there = there.restarted(Some(log), &[left, "gone"]).await;
    let told = there.until(&device, |d| unreadable(d) == [0, 1, 0, had - 1]);
    assert_eq!(told.await.records, had);
    for id in &lost[1..] {
        assert!(there.chunks.delete_chunk_force(id).await.unwrap());
    }
    let told = there
        .until(&device, |d| unreadable(d) == [0, 1, 0, 0])
        .await;
    assert_eq!((told.state.as_str(), told.records), ("evacuating", 1));
    assert!(there.remove(&device).await.is_err());
    let again = chunk(lost[0].0[0], 3 * MIB);
    assert!(there.chunks.write_chunk(again, "p").await.unwrap());
    there.until(&device, |d| d.state == "removed").await;
    let taken = there.remove(&device).await.unwrap();
    assert_eq!((&taken.path, taken.can_be_pulled), (&gone, false));
}

/// D7: nobody deletes the parts of an upload that was given up. They do not hold the device for
/// ever.
#[tokio::test(flavor = "multi_thread")]
async fn what_nothing_asks_for_all_day_is_given_up() {
    let mut there = There::new().await;
    let device = there.device();
    let had = there.get(&device).await.records;
    let gone = there.get(&device).await.path;
    let left = if gone.ends_with('a') { "b" } else { "a" };
    there.orphan_after = Duration::from_secs(1);
    let log = with_a_shard();
    let names = [left, "gone"];
    let there = there.restarted(Some(Arc::clone(&log)), &names).await;
    there.fence.set_held(1);
    there.evacuate(&device).await.unwrap();
    let told = there.until(&device, |d| unreadable(d) == [0, 0, 0, had]);
    assert_eq!(told.await.records, had);
    // No other node has them, so the upload that they are of would be lost with them.
    let told = there.until(&device, |d| unreadable(d) == [0, had, 0, 0]);
    assert_eq!(told.await.records, had);
    for n in 1..=8 {
        let id = ChunkId([n; 32]);
        asked_for(&log, id).await;
        let of = OrgId(uuid::Uuid::nil());
        assert!(log.decrement_chunk_refcount(SHARD, of, id).await.unwrap());
    }
    let told = there.until(&device, |d| unreadable(d) == [0, 0, had, 0]);
    assert_eq!(told.await.records, had);
    there.fence.set_held(0);
    there.until(&device, |d| d.state == "removed").await;
}

/// D7: what a device did not give, and gives again, is served after a cancel. The cancel does
/// not wait until all of it is read.
#[tokio::test(flavor = "multi_thread")]
async fn what_can_be_read_again_is_served_after_a_cancel() {
    let there = There::new().await;
    let device = there.device();
    let path = there.get(&device).await.path;
    let good = std::fs::read(&path).unwrap();
    let write = |bytes: &[u8]| {
        use std::os::unix::fs::FileExt as _;
        let file = std::fs::OpenOptions::new().write(true).open(&path);
        file.unwrap().write_all_at(bytes, 0).unwrap();
    };
    write(&vec![0; good.len()]);
    there.evacuate(&device).await.unwrap();
    let had = there.get(&device).await.records;
    there
        .until(&device, |d| unreadable(d) == [0, 0, 0, had])
        .await;
    write(&good);
    let id = uuid::Uuid::parse_str(&device).unwrap().into_bytes();
    there.devices.cancel(id).await.unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    for n in 1..=8 {
        while there
            .chunks
            .read_chunk(&ChunkId([n; 32]), None)
            .await
            .is_err()
        {
            assert!(Instant::now() < until, "chunk {n}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// D7 and I-C2b: a piece that the rows do not ask for is dropped, unless something is held.
#[tokio::test(flavor = "multi_thread")]
async fn a_piece_that_is_not_needed_is_dropped_unless_something_is_held() {
    let there = There::new().await;
    // One device has the whole copy, and the other a fragment from another time.
    let mut found = None;
    for n in 20..40 {
        let on = |d: &pb::DeviceInfo| (d.device_id.clone(), d.records);
        let all = there.all_told().await;
        let before: Vec<_> = all.iter().map(on).collect();
        let whole = there.chunks.write_chunk(chunk(n, 3 * MIB), "p").await;
        assert!(whole.unwrap());
        let between: Vec<_> = there.all_told().await.iter().map(on).collect();
        let part = there.chunks.write_fragment(1, chunk(n, 64), "p").await;
        part.unwrap();
        let after: Vec<_> = there.all_told().await.iter().map(on).collect();
        let changed = |a: &[(String, u64)], b: &[(String, u64)]| {
            let mut both = a.iter().zip(b);
            both.find(|(a, b)| a != b).unwrap().0 .0.clone()
        };
        let (whole, part) = (changed(&before, &between), changed(&between, &after));
        if whole != part {
            found = Some((n, part));
            break;
        }
    }
    let (n, device) = found.expect("a pool that spreads its data");
    let gone = there.get(&device).await.path;
    let left = if gone.ends_with('a') { "b" } else { "a" };
    let log = with_a_shard();
    asked_for(&log, ChunkId([n; 32])).await;
    let there = there.restarted(Some(log), &[left, "gone"]).await;
    let had = there.get(&device).await.records;
    there.fence.set_held(1);
    there.evacuate(&device).await.unwrap();
    let told = there
        .until(&device, |d| unreadable(d) == [0, 0, 1, had - 1])
        .await;
    assert_eq!(told.records, had);
    there.fence.set_held(0);
    let told = there.until(&device, |d| d.records < had).await;
    assert_eq!(told.records, had - 1);
    let whole = there.chunks.read_chunk(&ChunkId([n; 32]), None).await;
    assert_eq!(whole.unwrap().ciphertext.len(), 3 * MIB);
}

/// A caller that does not wait for the answer has begun the evacuation all the same.
#[tokio::test(flavor = "multi_thread")]
async fn an_evacuation_goes_on_without_its_caller() {
    let there = There::new().await;
    let device = there.device();
    let id = uuid::Uuid::parse_str(&device).unwrap().into_bytes();
    // The store is busy for so long that nobody waits any more.
    let (says, hears) = std::sync::mpsc::channel();
    let devices = Arc::clone(&there.devices);
    let busy = std::thread::spawn(move || {
        let _busy = devices.now();
        says.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    hears.recv().unwrap();
    let ask = there.devices.evacuate(id, 500);
    let gave_up = tokio::time::timeout(Duration::from_millis(100), ask).await;
    assert!(gave_up.is_err() && !busy.is_finished());
    let until = Instant::now() + Duration::from_secs(20);
    while there.get(&device).await.state != "removed" {
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// I-D2: that a device is missing, and that it is there again, is recorded once each.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_device_and_its_return_are_on_record_once() {
    let there = There::new().await;
    let device = there.device();
    let gone = there.get(&device).await.path;
    let left = if gone.ends_with('a') { "b" } else { "a" };
    let missing = format!("device {device} of node 1 is not there");
    let back = format!("device {device} of node 1 is there again");
    let mut there = there;
    let (a, b): (&[&str], &[&str]) = (&[left, "gone"], &["a", "b"]);
    for (names, lines) in [
        (a, vec![&missing]),
        (a, vec![&missing]),
        (b, vec![&missing, &back]),
        (b, vec![&missing, &back]),
        (a, vec![&missing, &back, &missing]),
    ] {
        there = there.restarted(None, names).await;
        let until = Instant::now() + Duration::from_secs(20);
        while there.trail.lines().len() < lines.len() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Time enough for what should not come.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let told = there.trail.lines();
        assert_eq!(told.iter().collect::<Vec<_>>(), lines);
    }
}

/// I-A8: the segments of the audit log keep to a tenth of the devices that stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_stays_if_the_audit_log_would_get_too_large_without_it() {
    let there = There::new().await;
    let segments = |n: u8| (n, chunk(n, 3 * MIB));
    for (n, segment) in (100..103).map(segments) {
        let stored = there.chunks.write_chunk(segment, AUDIT_SEGMENTS).await;
        assert!(stored.unwrap(), "{n}");
    }
    let on = there.chunks.segments_on_devices().await;
    let with = on.iter().max_by_key(|d| d.taken).unwrap();
    let refused = there.evacuate(&written(&with.device_id)).await.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("I-A8"), "{refused}");
    assert_eq!(there.get(&written(&with.device_id)).await.state, "healthy");
}

/// D1: a node speaks of its own devices only, and has no labels for them.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_lists_its_own_devices() {
    let there = There::new().await;
    let list = |pool: &str| {
        let pool_name = pool.to_owned();
        let ask = Request::new(pb::ListDevicesRequest { pool_name });
        there.admin.list_devices(ask)
    };
    let all = list("").await.unwrap().into_inner().devices;
    let told: Vec<_> = all.iter().map(|d| (d.node_id, d.state.as_str())).collect();
    assert_eq!(told, [(1, "healthy"); 2]);
    assert!(all.iter().all(|d| d.capacity_bytes > 60 * MIB as u64));
    assert_eq!(
        list("fast").await.unwrap_err().code(),
        Code::InvalidArgument
    );

    for id in ["", "dev-1", "00000000-0000-0000-0000-000000000001"] {
        let code = if id.is_empty() {
            Code::InvalidArgument
        } else {
            Code::NotFound
        };
        assert_eq!(there.evacuate(id).await.unwrap_err().code(), code);
        assert_eq!(there.remove(id).await.unwrap_err().code(), code);
    }
    let add = Request::new(pb::AddDeviceRequest::default());
    let added = there.admin.add_device(add).await;
    assert_eq!(added.unwrap_err().code(), Code::Unimplemented);
    // An id that no device has is not in the audit log as one.
    assert_eq!(there.trail.lines(), [""; 0]);

    let none = StorageAdminGrpc::for_tests();
    let ask = Request::new(pb::ListDevicesRequest::default());
    let listed = none.list_devices(ask).await.unwrap().into_inner();
    assert_eq!(listed.devices, []);
}
