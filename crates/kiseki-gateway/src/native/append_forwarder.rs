//! #111: forward a built `ChunkAndDelta` append to the shard leader.
//!
//! When the local node is a follower for a write's target shard, the
//! gateway's forward-aware emit hands the built append here. We re-issue
//! it to the leader's `LogService.AppendChunkAndDelta` over the
//! proxy-client's channel pool (reusing #103's per-node data-port map +
//! the cluster's TLS posture). The leader `client_write`s it locally and
//! replicates back to all shard members — so write / delete /
//! multipart-complete all commit on a remote-led shard, for every
//! ingress (S3 / NFS / FUSE / native).

use std::sync::Arc;

use kiseki_common::ids::{ChunkId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_log::error::LogError;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::leases::LeaseProof;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendForwarder, Placed};
use kiseki_proto::v1::log_service_client::LogServiceClient;

use super::proxy_client::ProxyClient;

/// `AppendForwarder` over the [`ProxyClient`] channel pool. Dials the shard
/// leader's `LogService` on its data port.
pub struct ProxyAppendForwarder {
    proxy: Arc<ProxyClient>,
}

impl ProxyAppendForwarder {
    /// Wrap a configured proxy client (its peer-address map + channel
    /// pool are reused for `LogService` calls).
    #[must_use]
    pub fn new(proxy: Arc<ProxyClient>) -> Self {
        Self { proxy }
    }

    async fn append(
        &self,
        leader_node: NodeId,
        shard: ShardId,
        request: kiseki_proto::v1::AppendChunkAndDeltaRequest,
    ) -> Result<kiseki_proto::v1::AppendDeltaResponse, LogError> {
        let channel = self.proxy.acquire_channel(leader_node).await.map_err(|e| {
            tracing::warn!(
                error = %e,
                leader = leader_node.0,
                "append-forward (#111): could not reach shard leader",
            );
            LogError::Unavailable
        })?;
        let answer = LogServiceClient::new(channel)
            .append_chunk_and_delta(request)
            .await;
        answer.map(tonic::Response::into_inner).map_err(|e| {
            tracing::warn!(
                error = %e,
                leader = leader_node.0,
                "append-forward (#111): leader LogService.AppendChunkAndDelta failed",
            );
            refusal(&e, shard)
        })
    }
}

/// What the leader of `shard` answered. That the key is another shard's, the
/// gateway has to know: it sends the write there (ADR-033 §3a).
fn refusal(answer: &tonic::Status, shard: ShardId) -> LogError {
    let moved = LogError::KeyOutOfRange(shard);
    // Word for word: gRPC itself has other uses for the code.
    if answer.code() == tonic::Code::OutOfRange && answer.message() == moved.to_string() {
        return moved;
    }
    LogError::Unavailable
}

/// What the leader of `shard` answered to who gives up a reference. That another shard counts
/// for it has to be known: that one is asked then (ADR-034 §2b).
fn refused_count(answer: &tonic::Status, shard: ShardId) -> LogError {
    let elsewhere = LogError::CountsElsewhere(shard);
    if answer.code() == tonic::Code::FailedPrecondition && answer.message() == elsewhere.to_string()
    {
        return elsewhere;
    }
    LogError::Unavailable
}

#[async_trait::async_trait]
impl AppendForwarder for ProxyAppendForwarder {
    async fn forward_append(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let proto = kiseki_log::grpc::append_chunk_and_delta_request_to_proto(&req);
        let answer = self.append(leader_node, req.delta.shard_id, proto).await?;
        Ok(SequenceNumber(answer.sequence))
    }

    async fn forward_once(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<LeaseProof>,
    ) -> Result<Placed, LogError> {
        let proto = kiseki_log::grpc::append_once_to_proto(&req, seq, &under);
        let answer = self.append(leader_node, req.delta.shard_id, proto).await?;
        kiseki_log::grpc::once_from_proto(&answer)
    }

    // Phase 16c / I-C2 (#111, delete half): re-issue the cluster
    // refcount decrement against the shard leader's `LogService` over
    // the same channel pool. Loop-safe — the leader commits locally
    // (its handler does not chain another forward).
    async fn forward_decrement_chunk_refcount(
        &self,
        leader_node: NodeId,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        let channel = self.proxy.acquire_channel(leader_node).await.map_err(|e| {
            tracing::warn!(
                error = %e,
                leader = leader_node.0,
                "decrement-forward (#111): could not reach shard leader",
            );
            LogError::Unavailable
        })?;
        let proto = kiseki_proto::v1::DecrementChunkRefcountRequest {
            shard_id: Some(kiseki_proto::v1::ShardId {
                value: shard_id.0.to_string(),
            }),
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: tenant_id.0.to_string(),
            }),
            chunk_id: Some(kiseki_proto::v1::ChunkId {
                value: chunk_id.0.to_vec(),
            }),
        };
        let resp = LogServiceClient::new(channel)
            .decrement_chunk_refcount(proto)
            .await
            .map_err(|e| {
                tracing::warn!(
                    error = %e,
                    leader = leader_node.0,
                    "decrement-forward (#111): leader LogService.DecrementChunkRefcount failed",
                );
                refused_count(&e, shard_id)
            })?;
        Ok(resp.into_inner().tombstoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_log::grpc::to_status;

    #[test]
    fn the_leader_says_if_it_cannot_tell() {
        for (ruled_out, expected) in [
            (false, Placed::In(SequenceNumber(7))),
            (true, Placed::RuledOut(SequenceNumber(7))),
        ] {
            let sequence = 7;
            let answer = kiseki_proto::v1::AppendDeltaResponse {
                sequence,
                ruled_out,
                fenced: None,
            };
            assert_eq!(
                kiseki_log::grpc::once_from_proto(&answer).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn a_forwarded_count_says_that_another_shard_has_it() {
        let shard = ShardId(uuid::Uuid::from_u128(7));
        let elsewhere = |status: &tonic::Status| {
            let refused = refused_count(status, shard);
            matches!(refused, LogError::CountsElsewhere(at) if at == shard)
        };
        assert!(elsewhere(&to_status(&LogError::CountsElsewhere(shard))));
        assert!(!elsewhere(&to_status(&LogError::MaintenanceMode(shard))));
        assert!(!elsewhere(&to_status(&LogError::Unavailable)));
    }

    #[test]
    fn a_forwarded_append_keeps_the_refusal_by_range() {
        let shard = ShardId(uuid::Uuid::from_u128(7));
        let moved = |status: &tonic::Status| {
            let refused = refusal(status, shard);
            matches!(refused, LogError::KeyOutOfRange(at) if at == shard)
        };
        assert!(moved(&to_status(&LogError::KeyOutOfRange(shard))));
        assert!(!moved(&to_status(&LogError::ShardNotFound(shard))));
        assert!(!moved(&tonic::Status::out_of_range("message too large")));
    }
}
