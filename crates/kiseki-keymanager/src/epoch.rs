//! Epoch management — create, rotate, retain master keys.
//!
//! The key manager stores one master key per epoch. During rotation,
//! two epochs coexist (I-K6). Old epoch keys are retained until all
//! chunks encrypted under that epoch have been re-wrapped.

use std::sync::Arc;

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;

use crate::error::KeyManagerError;
use crate::retirement::{Quiet, Retirement};

/// Metadata about a key epoch.
#[derive(Clone, Debug)]
pub struct EpochInfo {
    /// Epoch identifier.
    pub epoch: KeyEpoch,
    /// Whether this is the current (active) epoch for new operations.
    pub is_current: bool,
    /// Whether background re-wrapping from this epoch is complete.
    pub migration_complete: bool,
}

/// Key manager operations trait.
///
/// All methods are async to support Raft-backed implementations where
/// writes go through `raft.client_write().await`. In-memory
/// implementations trivially wrap sync code.
///
/// All methods take `&self` — implementations use interior mutability.
///
/// `fetch_master_key` returns `Arc<SystemMasterKey>` (not a reference)
/// because Raft-backed stores cannot return borrows into replicated
/// state.
///
/// Implementations: `MemKeyStore` (in-memory, for testing),
/// `RaftKeyStore` (Raft-backed, production).
#[tonic::async_trait]
pub trait KeyManagerOps: Send + Sync {
    /// Fetch the master key for a given epoch.
    async fn fetch_master_key(
        &self,
        epoch: KeyEpoch,
    ) -> Result<Arc<SystemMasterKey>, KeyManagerError>;

    /// Get the current (latest) epoch.
    async fn current_epoch(&self) -> Result<KeyEpoch, KeyManagerError>;

    /// Rotate the system master key — creates a new epoch with a fresh
    /// CSPRNG-generated master key.
    async fn rotate(&self) -> Result<KeyEpoch, KeyManagerError>;

    /// Whether this instance can perform a write now: false on a follower
    /// of a replicated key group.
    async fn leads(&self) -> bool {
        true
    }

    /// Mark an old epoch's migration as complete.
    async fn mark_migration_complete(&self, epoch: KeyEpoch) -> Result<(), KeyManagerError>;

    /// List all epochs and their status.
    async fn list_epochs(&self) -> Vec<EpochInfo>;

    /// Ask that nothing needs `wanted.up_to` and the epochs before it any more
    /// (ADR-003 Rev 3). Only the replicated key group can keep that in mind.
    async fn retire(&self, _wanted: Retirement) -> Result<(), KeyManagerError> {
        Err(KeyManagerError::Unavailable)
    }

    /// Give a retirement up.
    async fn cancel_retirement(&self, _id: uuid::Uuid) -> Result<(), KeyManagerError> {
        Err(KeyManagerError::Unavailable)
    }

    /// The retirement that goes on.
    async fn retirement(&self) -> Option<Retirement> {
        None
    }

    /// Whether the storage nodes have nothing any more under the epochs of the
    /// retirement `id`, as their control plane's leader finds it at `at_ms`.
    async fn storage_said(
        &self,
        _id: uuid::Uuid,
        _has_nothing: bool,
        _at_ms: u64,
    ) -> Result<(), KeyManagerError> {
        Err(KeyManagerError::Unavailable)
    }

    /// Destroy the keys of the retirement `id`, for good, and say up to which
    /// epoch. That nobody needs them is for the caller to know, who judged it by the
    /// quiet time that began at `since_ms`. Refused if another one has begun.
    async fn destroy_epochs(
        &self,
        _id: uuid::Uuid,
        _since_ms: u64,
    ) -> Result<u64, KeyManagerError> {
        Err(KeyManagerError::Unavailable)
    }

    /// The last retirement whose keys are destroyed.
    async fn destroyed(&self) -> Option<uuid::Uuid> {
        None
    }

    /// Since when they say so without a break.
    async fn quiet(&self) -> Option<Quiet> {
        None
    }
}
