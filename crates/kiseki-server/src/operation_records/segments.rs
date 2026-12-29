//! The segments of the audit log as objects of the cluster's own namespace: replicated,
//! encrypted and repaired like any other.

use std::sync::Arc;
use std::time::Duration;

use kiseki_audit::operations::ship::{NotTaken, Objects};
use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::Requester;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadSurface, WriteRequest, WriteSurface};

const PLACE: NamespaceId = NamespaceId::AUDIT_SEGMENTS;
/// The only place that acts as the cluster.
static WHO: Requester = Requester::cluster();

/// Through this node's gateway.
#[derive(Debug)]
pub struct Segments<G> {
    gateway: Arc<G>,
    /// Within this time every node has on its disk what it acknowledged before.
    flushed: Duration,
}

impl<G> Segments<G> {
    /// `flush` is how often nodes write chunks to their disks.
    #[must_use]
    pub fn new(gateway: Arc<G>, flush: Duration) -> Self {
        // One that is running, and the next one.
        let flushed = flush * 2 + Duration::from_millis(100);
        Self { gateway, flushed }
    }
}

#[allow(clippy::needless_pass_by_value, reason = "it is given to `map_err`")]
fn not_taken(error: GatewayError) -> NotTaken {
    NotTaken(format!("a segment of the audit log: {error}"))
}

/// Its id is of its content, so what is stored again under it is the same.
fn name(id: CompositionId) -> String {
    id.0.to_string()
}

impl<G: GatewayOps + 'static> Objects for Segments<G> {
    async fn put(&self, id: CompositionId, bytes: Vec<u8>) -> Result<(), NotTaken> {
        let request = WriteRequest {
            name: Some(name(id)),
            // The group is told of it next, so it has to be in the log.
            surface: WriteSurface::Nfs,
            ..WriteRequest::new(WHO.clone(), PLACE, bytes)
        };
        match self.gateway.write(request.clone()).await {
            Ok(_) => return Ok(()),
            // The first one of the cluster makes the place.
            Err(GatewayError::NamespaceNotFound(_)) => {}
            Err(error) => return Err(not_taken(error)),
        }
        let made = self.gateway.make_namespace(&WHO, PLACE, "audit segments");
        made.await.map_err(not_taken)?;
        let stored = self.gateway.write(request).await;
        stored.map(drop).map_err(not_taken)
    }

    async fn settle(&self) -> Result<(), NotTaken> {
        self.gateway.fsync_pending().await.map_err(not_taken)?;
        // The other nodes have acknowledged their copies, and say nothing of their disks.
        tokio::time::sleep(self.flushed).await;
        Ok(())
    }

    async fn get(&self, id: CompositionId) -> Result<Vec<u8>, NotTaken> {
        // What this node stored a moment ago has to be there.
        let floor = self.gateway.posix_read_floor(PLACE).await;
        floor.map_err(not_taken)?;
        let there = self
            .gateway
            .lookup_object_by_name(&WHO, PLACE, &name(id))
            .await;
        let Some(composition_id) = there.map_err(not_taken)? else {
            return Err(NotTaken("a segment of the audit log is not there".into()));
        };
        let mut bytes = Vec::new();
        loop {
            let request = ReadRequest {
                who: WHO.clone(),
                namespace_id: PLACE,
                composition_id,
                offset: bytes.len() as u64,
                length: u64::MAX,
                surface: ReadSurface::PosixFloorMet,
            };
            let read = self.gateway.read(request).await.map_err(not_taken)?;
            if read.eof || read.data.is_empty() {
                bytes.extend(read.data);
                return Ok(bytes);
            }
            bytes.extend(read.data);
        }
    }

    async fn delete(&self, id: CompositionId) -> Result<(), NotTaken> {
        let gone = self.gateway.delete_by_name(&WHO, PLACE, &name(id)).await;
        gone.map(drop).map_err(not_taken)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use kiseki_common::ids::OrgId;
    use kiseki_gateway::InMemoryGateway;

    use super::*;

    pub fn gateway() -> Arc<InMemoryGateway> {
        Arc::new(gateway_with(kiseki_chunk::arc_async(
            kiseki_chunk::store::ChunkStore::new(),
        )))
    }

    fn gateway_with(chunks: Arc<dyn kiseki_chunk::AsyncChunkOps>) -> InMemoryGateway {
        let gateway = InMemoryGateway::new(
            kiseki_composition::composition::CompositionStore::new(),
            chunks,
            kiseki_crypto::keys::SystemMasterKey::new(
                [0xAB; 32],
                kiseki_common::tenancy::KeyEpoch(1),
            ),
        );
        // As every server has: it judges by lists.
        gateway.set_rights_source(Arc::new(crate::cluster_control::rights::NothingKept));
        gateway
    }

    const ID: CompositionId = CompositionId(uuid::Uuid::from_u128(5));

    #[tokio::test]
    async fn a_segment_is_stored_read_and_deleted() {
        let segments = Segments::new(gateway(), Duration::ZERO);
        assert!(segments.get(ID).await.is_err());
        let long: Vec<u8> = (0..3_000_000_u32).map(|n| n.to_le_bytes()[1]).collect();
        // Again, because the answer was lost.
        for _ in 0..2 {
            segments.put(ID, long.clone()).await.unwrap();
            assert!(segments.get(ID).await.unwrap() == long);
        }
        segments.delete(ID).await.unwrap();
        assert!(segments.get(ID).await.is_err());
        // That it is not there any more is no error.
        segments.delete(ID).await.unwrap();
    }

    /// What segments take is measured (ADR-009 §4), and no tenant's object counts as one.
    #[tokio::test]
    async fn only_a_segment_is_stored_as_one() {
        for pool in [None, Some("p")] {
            let dir = tempfile::tempdir().unwrap();
            let (device, meta) = (dir.path().join("device"), dir.path().join("meta"));
            let store = kiseki_chunk::PersistentChunkStore::init(&device, &meta, 64 << 20);
            let store = store.unwrap();
            pool.inspect(|name| {
                store.add_pool(kiseki_chunk::AffinityPool {
                    name: (*name).into(),
                    capacity_bytes: 1 << 30,
                    ..Default::default()
                });
            });
            let chunks = kiseki_chunk::arc_async(store);
            // It keeps what is small inline, but no segment.
            let small = kiseki_chunk::SmallObjectStore::open(&dir.path().join("small"));
            let there = gateway_with(Arc::clone(&chunks));
            let there = Arc::new(there.with_inline_threshold(4096, Arc::new(small.unwrap())));
            let taken = || async { chunks.segments_on_devices().await[0].taken };

            let tenant = Requester::unidentified(OrgId(uuid::Uuid::from_u128(1)));
            let place = NamespaceId(uuid::Uuid::from_u128(2));
            let made = there.make_namespace(&tenant, place, "b").await;
            made.unwrap();
            let mut write = WriteRequest::new(tenant, place, vec![1; 100_000]);
            write.name = Some("o".into());
            write.tier = Some(kiseki_chunk::AUDIT_SEGMENTS.into());
            there.write(write).await.unwrap();
            assert!(chunks.storage_stats().await.device_used_bytes >= 100_000);
            assert_eq!(taken().await, 0, "{pool:?}");

            let segments = Segments::new(there, Duration::ZERO);
            segments.put(ID, vec![1, 2, 3]).await.unwrap();
            assert!(taken().await > 0, "{pool:?}");
        }
    }

    /// The segments have records of every tenant in them.
    #[tokio::test]
    async fn nobody_from_outside_comes_to_the_segments() {
        let there = gateway();
        let segments = Segments::new(Arc::clone(&there), Duration::ZERO);
        let outside = [
            Requester::unidentified(OrgId::CLUSTER),
            Requester::unidentified(OrgId(uuid::Uuid::from_u128(1))),
        ];
        for who in &outside {
            // Nor could somebody have the place before.
            let made = there.make_namespace(who, PLACE, "mine").await;
            assert!(made.is_err(), "{who:?}");
        }
        segments.put(ID, b"who did what".to_vec()).await.unwrap();
        let (cluster, called) = (Requester::cluster(), name(ID));
        let object = there.lookup_object_by_name(&cluster, PLACE, &called);
        let object = object.await.unwrap().unwrap();
        for who in outside {
            let read = ReadRequest {
                who: who.clone(),
                namespace_id: PLACE,
                composition_id: object,
                offset: 0,
                length: 100,
                surface: ReadSurface::Object,
            };
            assert!(there.read(read).await.is_err(), "{who:?}");
            let written = WriteRequest {
                name: Some(name(ID)),
                ..WriteRequest::new(who.clone(), PLACE, b"nothing".to_vec())
            };
            assert!(there.write(written).await.is_err(), "{who:?}");
            assert!(there.delete(&who, PLACE, object).await.is_err(), "{who:?}");
            let gone = there.delete_by_name(&who, PLACE, &name(ID)).await;
            assert!(gone.is_err(), "{who:?}: {gone:?}");
            let listed = there.list(&who, PLACE).await;
            assert!(listed.is_err(), "{who:?}: {listed:?}");
        }
        assert_eq!(segments.get(ID).await.unwrap(), b"who did what");
    }
}
