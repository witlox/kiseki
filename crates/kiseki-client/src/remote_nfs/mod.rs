//! NFS client library — `NFSv3`, `NFSv4.1`/`NFSv4.2`, and `pNFS` over TCP.
//!
//! Each version implements `GatewayOps` so BDD steps use the same
//! interface regardless of protocol version. ADR-023 D7.
//!
//! Shared ONC RPC transport lives here; version-specific COMPOUND
//! (v4) or procedure (v3) logic lives in submodules.

#![cfg(feature = "remote-nfs")]

pub mod transport;
pub mod v3;
pub mod v4;

use kiseki_common::ids::CompositionId;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::nfs_ops::{file_handle, object_handle, FileHandle};

/// The id of the file that a server's handle leads to.
fn file_of(fh: &[u8]) -> Result<CompositionId, GatewayError> {
    fh.get(..16)
        .and_then(|id| uuid::Uuid::from_slice(id).ok())
        .map(CompositionId)
        .ok_or_else(|| GatewayError::ProtocolError("not a handle of this server".into()))
}

/// What `id` can be, to be tried in this order: a file, as a write over NFS
/// answers it, or an object, as S3 does.
fn handles_of(id: CompositionId) -> [FileHandle; 2] {
    [file_handle(id), object_handle(id)]
}
