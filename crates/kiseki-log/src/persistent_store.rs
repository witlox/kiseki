//! Persistent shard store — wraps `MemShardStore` + `FjallLogStore`.
//!
//! Every delta append is written to both the in-memory store (fast
//! reads) and the fjall keyspace (durability). On startup, reloads
//! from fjall into memory. Per ADR-022 rev-2 (fjall successor on
//! the Raft log path; the same backend that backs the openraft
//! `RaftLogStorage` impl).

use std::path::Path;

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_raft::FjallLogStore;

use crate::delta::Delta;
use crate::error::LogError;
use crate::shard::{ShardConfig, ShardInfo, ShardState};
use crate::store::MemShardStore;
use crate::traits::{AppendDeltaRequest, LogOps, ReadDeltasRequest};

/// Persistent shard store — in-memory + fjall for durability.
pub struct PersistentShardStore {
    mem: MemShardStore,
    store: FjallLogStore,
}

impl PersistentShardStore {
    /// Open or create a persistent store at the given path.
    ///
    /// If the fjall keyspace contains existing data, it is loaded
    /// into the in-memory store on startup.
    pub async fn open(path: &Path) -> Result<Self, LogError> {
        let store = FjallLogStore::open(path).map_err(|_| LogError::Unavailable)?;
        let mem = MemShardStore::new();

        let mut s = Self { mem, store };
        s.reload().await;
        Ok(s)
    }

    /// Open in eventual-durability mode: writes commit with
    /// `PersistMode::Buffer` instead of `SyncAll`. Caller MUST
    /// drive a periodic [`FjallLogStore::flush`] task (e.g. via
    /// the runtime's `KISEKI_RAFT_FLUSH_INTERVAL_MS` knob) to
    /// bound the loss window. Mirrors the composition store's
    /// eventual-durability mode — same R-3/EC-4+2 + scrub recovery
    /// contract.
    pub async fn open_eventual(path: &Path) -> Result<Self, LogError> {
        let store = FjallLogStore::open(path)
            .map_err(|_| LogError::Unavailable)?
            .with_eventual_durability(true);
        let mem = MemShardStore::new();
        let mut s = Self { mem, store };
        s.reload().await;
        Ok(s)
    }

    /// Borrow the underlying log store. The runtime uses this to
    /// register the periodic flusher when eventual durability is
    /// enabled, and to wire `fsync_pending()` so explicit
    /// `fsync(2)` calls flush the Raft log alongside the
    /// composition + chunk stores.
    #[must_use]
    pub fn fjall(&self) -> &FjallLogStore {
        &self.store
    }

    /// Create a shard (delegates to in-memory store + persists metadata).
    pub fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        self.mem.create_shard(shard_id, tenant_id, node_id, config);
        // Persist shard metadata.
        let key = format!("shard:{}", shard_id.0);
        let meta = ShardMeta {
            shard_id_bytes: *shard_id.0.as_bytes(),
            tenant_id_bytes: *tenant_id.0.as_bytes(),
            node_id: node_id.0,
        };
        let _ = self.store.set_meta(&key, &meta);
    }

    /// Reload all data from the persistent store into the in-memory
    /// store.
    ///
    /// Iterates persisted shard metadata and deltas, re-creates shards
    /// and replays deltas into the in-memory store.
    async fn reload(&mut self) {
        // MVP: shard metadata not iterated. Shards are re-created via
        // bootstrap on startup. Deltas replayed below.

        // Reload deltas — iterate all entries in the log table.
        if let Ok(entries) = self.store.range::<PersistedDelta>(1, u64::MAX) {
            use kiseki_common::ids::{NodeId, OrgId, ShardId};
            use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

            // First pass: collect unique shard IDs and ensure they exist.
            let mut seen_shards = std::collections::HashSet::new();
            for (_, delta) in &entries {
                let shard_id = ShardId(uuid::Uuid::from_bytes(delta.shard_id_bytes));
                if seen_shards.insert(shard_id) {
                    let tenant_id = OrgId(uuid::Uuid::from_bytes(delta.tenant_id_bytes));
                    // Create shard if not already exists (idempotent).
                    self.mem.create_shard(
                        shard_id,
                        tenant_id,
                        NodeId(1),
                        crate::shard::ShardConfig::default(),
                    );
                }
            }

            // Second pass: replay deltas.
            for (_seq, delta) in entries {
                let shard_id = ShardId(uuid::Uuid::from_bytes(delta.shard_id_bytes));
                let tenant_id = OrgId(uuid::Uuid::from_bytes(delta.tenant_id_bytes));
                let operation = match delta.operation {
                    0 => crate::delta::OperationType::Create,
                    1 => crate::delta::OperationType::Update,
                    2 => crate::delta::OperationType::Delete,
                    3 => crate::delta::OperationType::Rename,
                    4 => crate::delta::OperationType::SetAttribute,
                    5 => crate::delta::OperationType::Finalize,
                    6 => crate::delta::OperationType::NamespaceCreate,
                    _ => crate::delta::OperationType::MigrateChunkLocations,
                };
                let timestamp = DeltaTimestamp {
                    hlc: HybridLogicalClock {
                        physical_ms: delta.hlc_physical_ms,
                        logical: delta.hlc_logical,
                        node_id: NodeId(delta.hlc_node_id),
                    },
                    wall: WallTime {
                        millis_since_epoch: delta.wall_millis,
                        timezone: delta.wall_timezone.clone(),
                    },
                    quality: match delta.clock_quality {
                        1 => ClockQuality::Ptp,
                        2 => ClockQuality::Gps,
                        3 => ClockQuality::Unsync,
                        _ => ClockQuality::Ntp,
                    },
                };
                let _ = self
                    .mem
                    .append_delta(AppendDeltaRequest {
                        shard_id,
                        tenant_id,
                        operation,
                        timestamp,
                        hashed_key: delta.hashed_key,
                        chunk_refs: vec![],
                        payload: delta.payload,
                        has_inline_data: delta.has_inline_data,
                    })
                    .await;
            }
            tracing::info!(
                shard_count = seen_shards.len(),
                "shards restored from persistent log store"
            );
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ShardMeta {
    shard_id_bytes: [u8; 16],
    tenant_id_bytes: [u8; 16],
    node_id: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedDelta {
    shard_id_bytes: [u8; 16],
    tenant_id_bytes: [u8; 16],
    operation: u8,
    hashed_key: [u8; 32],
    payload: Vec<u8>,
    has_inline_data: bool,
    // Timestamp fields (added for timestamp fidelity across restart).
    hlc_physical_ms: u64,
    hlc_logical: u32,
    hlc_node_id: u64,
    wall_millis: u64,
    wall_timezone: String,
    clock_quality: u8,
}

#[async_trait::async_trait]
impl LogOps for PersistentShardStore {
    /// ADR-047: single-node `PersistentShardStore` has no peers and no
    /// per-shard `IntentStore` — `min_acks = 1` is satisfied by appending
    /// the intent's delta locally. Single-node decoupled-ack collapses
    /// to a synchronous append (there is nothing to decouple against).
    async fn put_intent_and_fan(
        &self,
        _shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
        self.append_chunk_and_delta(intent.append).await.map(|_| ())
    }

    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        // Write to in-memory first (assigns sequence number).
        let seq = self.mem.append_delta(req.clone()).await?;

        // Persist the full request for reload-on-restart.
        let persisted = PersistedDelta {
            shard_id_bytes: *req.shard_id.0.as_bytes(),
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: match req.operation {
                crate::delta::OperationType::Create => 0,
                crate::delta::OperationType::Update => 1,
                crate::delta::OperationType::Delete => 2,
                crate::delta::OperationType::Rename => 3,
                crate::delta::OperationType::SetAttribute => 4,
                crate::delta::OperationType::Finalize => 5,
                crate::delta::OperationType::NamespaceCreate => 6,
                crate::delta::OperationType::MigrateChunkLocations => 7,
            },
            hashed_key: req.hashed_key,
            payload: req.payload,
            has_inline_data: req.has_inline_data,
            hlc_physical_ms: req.timestamp.hlc.physical_ms,
            hlc_logical: req.timestamp.hlc.logical,
            hlc_node_id: req.timestamp.hlc.node_id.0,
            wall_millis: req.timestamp.wall.millis_since_epoch,
            wall_timezone: req.timestamp.wall.timezone.clone(),
            clock_quality: match req.timestamp.quality {
                kiseki_common::time::ClockQuality::Ntp => 0,
                kiseki_common::time::ClockQuality::Ptp => 1,
                kiseki_common::time::ClockQuality::Gps => 2,
                kiseki_common::time::ClockQuality::Unsync => 3,
            },
        };
        // I-L2 (durable before ack): this was `let _ = …`, so a backing-store
        // write that failed was still acked as a durable success. Nothing
        // downstream re-checks it — `flush`/`fsync_pending` only persist what
        // already reached the store, and `read_deltas` is served from the
        // in-memory mirror — so the loss stayed invisible until a restart.
        //
        // Residual: the in-memory mirror has already applied the delta at
        // this point, so on failure the mirror is one delta ahead of the
        // durable log. That is the same state a crash between apply and
        // fsync leaves behind, and `reload()` drops it; refusing the ack is
        // strictly better than acking a write the log never took. A proper
        // rollback (or durable-first ordering) needs a sequence-reservation
        // seam on `MemShardStore` and is an architect call, not a local one.
        self.store.append(seq.0, &persisted).map_err(LogError::Io)?;

        Ok(seq)
    }

    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        self.mem.read_deltas(req).await
    }

    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        self.mem.shard_health(shard_id).await
    }

    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        self.mem.set_maintenance(shard_id, enabled).await
    }

    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.mem.truncate_log(shard_id).await
    }

    async fn gc_boundary(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.mem.gc_boundary(shard_id).await
    }

    /// Delegate to the inner mem store so a node-local position
    /// report reaches the real watermark machinery (the trait default
    /// would silently drop it).
    fn report_consumer_position(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) {
        self.mem
            .report_consumer_position(shard_id, consumer, position);
    }

    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        self.mem.compact_shard(shard_id).await
    }

    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        // Delegate to inherent method (persists metadata to the
        // backing fjall store).
        Self::create_shard(self, shard_id, tenant_id, node_id, config);
    }

    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]) {
        self.mem
            .update_shard_range(shard_id, range_start, range_end);
    }

    fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        self.mem.set_shard_state(shard_id, state);
    }

    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        self.mem.set_shard_config(shard_id, config);
    }

    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.mem.register_consumer(shard_id, consumer, position)
    }

    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.mem.advance_watermark(shard_id, consumer, position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::OperationType;
    use kiseki_common::ids::NodeId;
    use kiseki_common::time::*;

    fn test_shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(1))
    }
    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(100))
    }
    fn test_timestamp() -> DeltaTimestamp {
        DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn append_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersistentShardStore::open(&dir.path().join("log"))
            .await
            .unwrap();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        let seq = store
            .append_delta(AppendDeltaRequest {
                shard_id: test_shard(),
                tenant_id: test_tenant(),
                operation: OperationType::Create,
                timestamp: test_timestamp(),
                hashed_key: [0x42; 32],
                chunk_refs: vec![],
                payload: b"test payload".to_vec(),
                has_inline_data: true,
            })
            .await
            .unwrap();

        assert_eq!(seq, SequenceNumber(1));

        let deltas = store
            .read_deltas(ReadDeltasRequest {
                shard_id: test_shard(),
                from: SequenceNumber(1),
                to: SequenceNumber(1),
            })
            .await
            .unwrap();

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].header.sequence, SequenceNumber(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn records_persist_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("persist");

        // Write data.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(1),
                ShardConfig::default(),
            );
            store
                .append_delta(AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: test_timestamp(),
                    hashed_key: [0x01; 32],
                    chunk_refs: vec![],
                    payload: b"persisted".to_vec(),
                    has_inline_data: false,
                })
                .await
                .unwrap();
        }

        // Reopen — reload should restore the delta into in-memory store.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            let deltas = store
                .read_deltas(ReadDeltasRequest {
                    shard_id: test_shard(),
                    from: SequenceNumber(1),
                    to: SequenceNumber(1),
                })
                .await
                .unwrap();
            assert_eq!(deltas.len(), 1, "delta should survive reopen via reload");
            assert_eq!(deltas[0].payload.ciphertext, b"persisted");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timestamps_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ts");

        let ts = DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1_718_000_000_000,
                logical: 42,
                node_id: NodeId(7),
            },
            wall: WallTime {
                millis_since_epoch: 1_718_000_000_000,
                timezone: "Europe/Zurich".into(),
            },
            quality: ClockQuality::Ptp,
        };

        // Write delta with specific timestamp.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(7),
                ShardConfig::default(),
            );
            store
                .append_delta(AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: ts.clone(),
                    hashed_key: [0xAA; 32],
                    chunk_refs: vec![],
                    payload: b"timestamped".to_vec(),
                    has_inline_data: false,
                })
                .await
                .unwrap();
        }

        // Reopen and verify timestamp fidelity.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            let deltas = store
                .read_deltas(ReadDeltasRequest {
                    shard_id: test_shard(),
                    from: SequenceNumber(1),
                    to: SequenceNumber(1),
                })
                .await
                .unwrap();

            assert_eq!(deltas.len(), 1);
            let d = &deltas[0];
            assert_eq!(d.header.timestamp.hlc.physical_ms, 1_718_000_000_000);
            assert_eq!(d.header.timestamp.hlc.logical, 42);
            assert_eq!(d.header.timestamp.hlc.node_id, NodeId(7));
            assert_eq!(
                d.header.timestamp.wall.millis_since_epoch,
                1_718_000_000_000
            );
            assert_eq!(d.header.timestamp.wall.timezone, "Europe/Zurich");
            assert_eq!(d.header.timestamp.quality, ClockQuality::Ptp);
        }
    }

    /// Drive the backing fjall store into its terminal failure state
    /// (`Error::Poisoned`) by clobbering its directory and then writing
    /// until the flush worker trips. Returns the error text of the first
    /// failed backing-store append, or `None` if the store never failed
    /// within the bound (in which case the caller skips the assertion
    /// rather than asserting on a store that is still healthy).
    fn poison_backing_store(store: &PersistentShardStore, dir: &std::path::Path) -> Option<String> {
        std::fs::remove_dir_all(dir).ok()?;
        std::fs::write(dir, b"not a directory").ok()?;

        let filler: Vec<u8> = vec![0x5A; 64 * 1024];
        for i in 1_000_000u64..1_040_000 {
            if let Err(e) = store.fjall().append(i, &filler) {
                return Some(format!("{e}"));
            }
        }
        None
    }

    /// I-L2 (durable before ack): `append_delta` wrote the delta to the
    /// backing fjall store with `let _ = self.store.append(...)` and then
    /// returned `Ok(seq)` regardless. A backing-store write that was
    /// discarded was therefore acked as a durable success, and nothing
    /// downstream re-checks it — `flush`/`fsync_pending` only persist what
    /// already reached the store, and `read_deltas` is served from the
    /// in-memory mirror, so a dropped durable write is invisible until a
    /// restart silently loses it.
    ///
    /// The failure is injected through the real backing store: once its
    /// directory is gone, fjall's flush worker poisons the database and
    /// every subsequent `append` returns `Error::Poisoned`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: writes ~1 GiB through fjall to trip its poison flag"]
    async fn append_delta_surfaces_a_failed_durable_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ack");
        let store = PersistentShardStore::open(&path).await.unwrap();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        let req = |key: [u8; 32]| AppendDeltaRequest {
            shard_id: test_shard(),
            tenant_id: test_tenant(),
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: key,
            chunk_refs: vec![],
            payload: b"payload".to_vec(),
            has_inline_data: false,
        };

        // Baseline: a healthy store acks.
        store
            .append_delta(req([0x01; 32]))
            .await
            .expect("healthy append must succeed");

        let Some(backing_err) = poison_backing_store(&store, &path) else {
            // The backing store refused to fail within the bound. Assert
            // nothing rather than assert against a healthy store.
            eprintln!("backing store never failed — nothing to assert, skipping");
            return;
        };
        eprintln!("backing store now failing with: {backing_err}");

        // Confirm the injection really is live for the next write.
        store
            .fjall()
            .append(2_000_000u64, &b"probe".to_vec())
            .expect_err("backing store must still be failing");

        let result = store.append_delta(req([0x02; 32])).await;
        assert!(
            result.is_err(),
            "I-L2: append_delta acked {result:?} while the durable write \
             failed with: {backing_err}",
        );
    }
}
