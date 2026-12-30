//! Peer abstraction for the cluster fabric.
//!
//! The gRPC `ClusterChunkService` client lives behind this trait so
//! [`crate::ClusteredChunkStore`] stays unit-testable with mock peers.
//! Two transport bindings are implemented:
//! - [`tcp_framed`] — **default**. TCP-framed-postcard wire (ADR-042
//!   §2.2 applied to the fabric edge). 2026-06-01: closes the
//!   1.6 ms gRPC-on-loopback gap measured in the 3-node profile.
//! - [`grpc`] — legacy / fallback. Kept until every operator deploy
//!   is on a binary with the TCP-framed listener wired in.

use async_trait::async_trait;
use kiseki_chunk::{FragmentSet, StoredSet};
use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_crypto::envelope::Envelope;
use thiserror::Error;

pub mod grpc;
pub mod tcp_framed;

pub use grpc::{
    is_retriable_status, status_to_fabric_err, GrpcFabricPeer, FABRIC_CIPHERTEXT_MAX_BYTES,
    FABRIC_MAX_MESSAGE_BYTES, FABRIC_WRAPPER_HEADROOM_BYTES,
};
pub use tcp_framed::{TcpFramedFabricListener, TcpFramedFabricPeer};

/// Errors a fabric peer call can fail with. Maps onto the gRPC
/// status codes in the real impl: `NOT_FOUND` → `NotFound`,
/// `UNAVAILABLE` → `Unavailable`, etc.
#[derive(Clone, Debug, Error)]
pub enum FabricPeerError {
    /// Peer reachable but does not hold the requested fragment.
    #[error("fragment not found")]
    NotFound,
    /// Peer unreachable (network partition, node down).
    #[error("peer unavailable: {0}")]
    Unavailable(String),
    /// Peer rejected the call (auth/SAN failure or bad request).
    #[error("peer rejected: {0}")]
    Rejected(String),
    /// Catch-all for transport / protocol errors.
    #[error("peer transport error: {0}")]
    Transport(String),
}

/// One remote node in the cluster's fabric. The implementation owns
/// a connection (or a connection pool — step 6) to the peer's
/// `ClusterChunkService` endpoint.
#[async_trait]
pub trait FabricPeer: Send + Sync {
    /// Human-readable identifier used in logs / metrics. Typically
    /// the peer's node id.
    fn name(&self) -> &str;

    /// Place a fragment on the peer's local chunk store, or, here and below,
    /// a whole copy ([`kiseki_chunk::WHOLE_COPY`]).
    async fn put_fragment(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
        tenant_id: OrgId,
        pool_id: String,
        envelope: Envelope,
    ) -> Result<bool, FabricPeerError>;

    /// Read a fragment from the peer's local chunk store: that of `set`, or
    /// the one with the newest key.
    async fn get_fragment(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, FabricPeerError>;

    /// Delete a peer's local fragment. Idempotent: deleting an
    /// absent fragment returns `Ok(false)`.
    async fn delete_fragment(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
        tenant_id: OrgId,
    ) -> Result<bool, FabricPeerError>;

    /// The sets of which the peer has this fragment. None: it has no such
    /// fragment.
    async fn fragment_sets(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
    ) -> Result<Vec<StoredSet>, FabricPeerError>;

    /// One step of sealing a chunk again (ADR-003 Rev 3).
    async fn reseal(&self, _step: ResealStep) -> Result<Resealed, FabricPeerError> {
        Err(FabricPeerError::Unavailable(
            "it cannot seal a chunk again".into(),
        ))
    }
}

/// What the leader of a shard asks a node for while a chunk is sealed again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResealStep {
    /// Under which epoch it seals, and whether it takes parts now.
    SealsUnder,
    /// See [`kiseki_chunk::AsyncChunkOps::keep_durably`].
    Keep {
        /// Which part it is.
        index: u32,
        /// Where fragments go.
        pool: String,
        /// The part, sealed under the later key.
        part: Envelope,
        /// Of its ciphertext.
        digest: [u8; 32],
    },
    /// See [`kiseki_chunk::AsyncChunkOps::drop_older`].
    DropOlder {
        /// The chunk.
        chunk_id: ChunkId,
        /// Which fragment of it.
        index: u32,
        /// What stays.
        kept: FragmentSet,
        /// The last epoch of which nothing stays.
        up_to: u64,
    },
}

/// The answer to a [`ResealStep`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Resealed {
    /// It was done, or there was nothing to do. Of [`ResealStep::SealsUnder`]: it takes parts now.
    pub done: bool,
    /// Under which it seals, if that was asked. 0: it has no key.
    pub epoch: u64,
}
