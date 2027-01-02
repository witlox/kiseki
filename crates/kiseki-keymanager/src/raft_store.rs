//! Raft-ready key store — log-based state machine for epoch management.
//!
//! Implements the key manager as a deterministic state machine that
//! processes a log of commands. In production, the log is replicated
//! via Raft (ADR-007). The state machine itself is Raft-agnostic —
//! it processes commands and produces state transitions.
//!
//! In-memory commands hold plaintext key material — that's the
//! working set. Per Phase 14e, when this store is wrapped by
//! [`crate::persistent_store::PersistentKeyStore`], every command
//! written to the fjall log is sealed in an AES-GCM envelope keyed off
//! the node's identity (`node_identity` module). The Raft transport
//! between nodes is mTLS (I-Auth1), so plaintext-on-the-wire is also
//! covered.

use std::sync::{Arc, Mutex};

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use serde::{Deserialize, Serialize};

use crate::raft::slots::Owner;

use crate::epoch::{EpochInfo, KeyManagerOps};
use crate::error::KeyManagerError;
use crate::health::{KeyManagerHealth, KeyManagerStatus};
use kiseki_common::locks::LockOrDie;

/// Commands that can be applied to the key manager state machine.
///
/// These are the entries in the Raft log. The secrets in them, which
/// [`Self::secrets`] names, are sealed apart from the rest where the log is kept,
/// and are empty once they are destroyed (ADR-003, "Destroying the key").
#[derive(Clone, Serialize, Deserialize)]
pub enum KeyCommand {
    /// Create a new epoch with the given key material.
    CreateEpoch {
        /// Epoch number.
        epoch: u64,
        /// Key material — plaintext in the in-memory state machine,
        /// AES-GCM-sealed at the persistence boundary
        /// (see `persistent_store::EncryptedEntry`).
        key_material: Vec<u8>,
    },
    /// Rotate: mark a new epoch as current.
    RotateToEpoch {
        /// The epoch to make current.
        epoch: u64,
    },
    /// Mark an epoch's migration as complete.
    MarkMigrationComplete {
        /// The epoch to mark.
        epoch: u64,
    },
    /// Tenant key group only (GH #332): create a tenant's KEK (epoch 1)
    /// and its wrapped root. The first committed create wins; a later
    /// one for the same tenant is a no-op, and one for a shredded
    /// tenant is refused.
    CreateTenant {
        /// Tenant (organization) id.
        tenant: uuid::Uuid,
        /// 32-byte KEK.
        kek: Vec<u8>,
        /// Tenant root wrapped under `kek`.
        wrapped_root: Vec<u8>,
    },
    /// Tenant key group only: a new current KEK for a tenant, and the
    /// root re-wrapped under it. Earlier KEKs are kept.
    RotateTenantKek {
        /// Tenant id.
        tenant: uuid::Uuid,
        /// The new KEK's epoch.
        epoch: u64,
        /// 32-byte KEK.
        kek: Vec<u8>,
        /// Tenant root wrapped under `kek`.
        wrapped_root: Vec<u8>,
    },
    /// Tenant key group only: crypto-shred a tenant. Its KEKs and root
    /// leave the state machine and cannot be read in the log any more; a
    /// tombstone keeps the id from being re-created.
    ShredTenant {
        /// Tenant id.
        tenant: uuid::Uuid,
    },
    /// Tenant key group only (D26a): a cluster admin proposes a
    /// break-glass shred. Refused for an empty reason or a shredded tenant.
    ProposeTenantShred {
        /// Tenant id.
        tenant: uuid::Uuid,
        /// Mandatory reason.
        reason: String,
        /// Proposer's admin identity.
        proposer: String,
        /// Leader's clock at proposal, ms since the epoch.
        at_ms: u64,
        /// Objection window, fixed at proposal, ms.
        window_ms: u64,
    },
    /// D26a: a second cluster admin approves a request. Refused for the
    /// proposer, and once the request is executed or objected to.
    ApproveTenantShred {
        /// Request id.
        id: u64,
        /// Approver's admin identity.
        approver: String,
    },
    /// D26a: the tenant admin acknowledges or objects. The first answer
    /// stands; refused if `tenant` is not the request's tenant.
    RespondTenantShred {
        /// Request id.
        id: u64,
        /// The answering certificate's tenant.
        tenant: uuid::Uuid,
        /// The answer.
        response: crate::break_glass::TenantResponse,
    },
    /// D26a: run a request if `break_glass_shred_ready` says it may, at
    /// the leader's `at_ms`. Re-checked at apply, so a stale leader cannot
    /// run a request that became ineligible.
    ExecuteTenantShred {
        /// Request id.
        id: u64,
        /// Leader's clock, ms since the epoch.
        at_ms: u64,
    },
    /// System key group: the key group's deployment profile (owner
    /// decision 2026-12-19: the profile is per cluster; D26c-ii). The
    /// first record stands.
    SetGroupProfile {
        /// `production`, `test` or `dev`.
        profile: String,
    },
    /// As `ProposeTenantShred`, for a shred that is to run whatever has to
    /// be retained (`force_without_hold_check`, ADR-010 §4). A command of its
    /// own, because the fields of a command in the log are fixed.
    ProposeTenantShredUnchecked {
        /// Tenant id.
        tenant: uuid::Uuid,
        /// Mandatory reason.
        reason: String,
        /// Proposer's admin identity.
        proposer: String,
        /// Leader's clock at proposal, ms since the epoch.
        at_ms: u64,
        /// Objection window, fixed at proposal, ms.
        window_ms: u64,
    },
    /// System key group: a cluster admin asks that nothing needs these epochs
    /// any more (ADR-003 Rev 3). Refused if they are not before the current
    /// one, or are being retired already.
    RetireEpochs(crate::retirement::Retirement),
    /// The retirement with this id is not wanted any more. Another one, that
    /// has begun since, goes on.
    CancelRetirement {
        /// The retirement's id.
        id: uuid::Uuid,
    },
    /// System key group: what the storage nodes have under the epochs of a
    /// retirement, as their control plane's leader finds it.
    StorageSaid {
        /// The retirement's id.
        id: uuid::Uuid,
        /// No node has anything, and each has said so.
        has_nothing: bool,
        /// This group's leader's clock.
        at_ms: u64,
    },
    /// Tenant key group: a step towards a key of the tenant's own (ADR-028, "As built").
    OwnKey {
        /// Tenant id.
        tenant: uuid::Uuid,
        /// The step.
        step: crate::own_key::Step,
    },
    /// System key group: destroy the keys of all epochs up to the last one of this
    /// retirement. Refused if it does not go on, or something may be sealed under them.
    DestroyEpochs {
        /// The retirement's id.
        id: uuid::Uuid,
        /// Since when nobody had anything when the leader judged it ([`crate::retirement::Quiet`]).
        since_ms: u64,
    },
}

impl KeyCommand {
    /// The secrets in it, and whose they are. They go together.
    pub(crate) fn secrets(&mut self) -> Option<(Owner, Vec<&mut Vec<u8>>)> {
        match self {
            Self::CreateEpoch {
                epoch,
                key_material,
            } => Some((Owner::Epoch(*epoch), vec![key_material])),
            Self::CreateTenant {
                tenant,
                kek,
                wrapped_root,
            }
            | Self::RotateTenantKek {
                tenant,
                kek,
                wrapped_root,
                ..
            } => Some((Owner::Tenant(*tenant), vec![kek, wrapped_root])),
            Self::OwnKey {
                tenant,
                step: crate::own_key::Step::Fill { share, .. },
            } => Some((Owner::Tenant(*tenant), vec![&mut share.wrapped])),
            Self::RotateToEpoch { .. }
            | Self::MarkMigrationComplete { .. }
            | Self::ShredTenant { .. }
            | Self::ProposeTenantShred { .. }
            | Self::ProposeTenantShredUnchecked { .. }
            | Self::ApproveTenantShred { .. }
            | Self::RespondTenantShred { .. }
            | Self::ExecuteTenantShred { .. }
            | Self::SetGroupProfile { .. }
            | Self::RetireEpochs(_)
            | Self::CancelRetirement { .. }
            | Self::StorageSaid { .. }
            | Self::OwnKey { .. }
            | Self::DestroyEpochs { .. } => None,
        }
    }
}

/// What the log and the group have of it in memory goes when they are done with it.
impl Drop for KeyCommand {
    fn drop(&mut self) {
        for secret in self.secrets().into_iter().flat_map(|(_, secrets)| secrets) {
            zeroize::Zeroize::zeroize(secret);
        }
    }
}

// I-K8: neither prints key material.
impl std::fmt::Debug for KeyCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for KeyCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateEpoch { epoch, .. } => write!(f, "CreateEpoch(epoch={epoch})"),
            Self::RotateToEpoch { epoch } => write!(f, "RotateToEpoch(epoch={epoch})"),
            Self::MarkMigrationComplete { epoch } => {
                write!(f, "MarkMigrationComplete(epoch={epoch})")
            }
            Self::CreateTenant { tenant, .. } => write!(f, "CreateTenant({tenant})"),
            Self::RotateTenantKek { tenant, epoch, .. } => {
                write!(f, "RotateTenantKek({tenant}, epoch={epoch})")
            }
            Self::ShredTenant { tenant } => write!(f, "ShredTenant({tenant})"),
            Self::ProposeTenantShred {
                tenant, proposer, ..
            } => write!(f, "ProposeTenantShred({tenant}, by {proposer})"),
            Self::ApproveTenantShred { id, approver } => {
                write!(f, "ApproveTenantShred({id}, by {approver})")
            }
            Self::RespondTenantShred { id, response, .. } => {
                write!(f, "RespondTenantShred({id}, {response:?})")
            }
            Self::ExecuteTenantShred { id, .. } => write!(f, "ExecuteTenantShred({id})"),
            Self::SetGroupProfile { profile } => write!(f, "SetGroupProfile({profile})"),
            Self::ProposeTenantShredUnchecked {
                tenant, proposer, ..
            } => write!(f, "ProposeTenantShredUnchecked({tenant}, by {proposer})"),
            Self::RetireEpochs(r) => write!(f, "RetireEpochs(up to {}, by {})", r.up_to, r.by),
            Self::CancelRetirement { id } => write!(f, "CancelRetirement({id})"),
            Self::StorageSaid {
                id, has_nothing, ..
            } => {
                write!(f, "StorageSaid({id}, has nothing: {has_nothing})")
            }
            Self::OwnKey { tenant, step } => write!(f, "OwnKey({tenant}, {step})"),
            Self::DestroyEpochs { id, .. } => write!(f, "DestroyEpochs({id})"),
        }
    }
}

/// An epoch entry in the state machine.
struct EpochEntry {
    key: Arc<SystemMasterKey>,
    is_current: bool,
    migration_complete: bool,
}

/// State machine for the key manager.
///
/// Deterministic: given the same sequence of `KeyCommand`s, the state
/// machine always reaches the same state. This is the core property
/// that makes Raft replication correct.
struct StateMachine {
    epochs: Vec<EpochEntry>,
    status: KeyManagerStatus,
    /// Monotonic command index (last applied).
    last_applied: u64,
}

impl StateMachine {
    fn new() -> Self {
        Self {
            epochs: Vec::new(),
            status: KeyManagerStatus::Healthy,
            last_applied: 0,
        }
    }

    /// Apply a command to the state machine. Idempotent if replayed.
    fn apply(&mut self, index: u64, cmd: &KeyCommand) {
        if index <= self.last_applied {
            return; // already applied (idempotent replay)
        }
        self.last_applied = index;

        match cmd {
            KeyCommand::CreateEpoch {
                epoch,
                key_material,
            } => {
                if self.epochs.iter().any(|e| e.key.epoch.0 >= *epoch) {
                    return; // it exists, or is an earlier one (I-K6)
                }
                // A key that is not whole is none, and not filled up with zeros.
                let Ok(material) = <[u8; 32]>::try_from(key_material.as_slice()) else {
                    return;
                };

                // Demote any current epoch.
                for entry in &mut self.epochs {
                    entry.is_current = false;
                }

                self.epochs.push(EpochEntry {
                    key: Arc::new(SystemMasterKey::new(material, KeyEpoch(*epoch))),
                    is_current: true,
                    migration_complete: false,
                });
            }
            KeyCommand::RotateToEpoch { epoch } => {
                // #373 item 5: an unknown epoch changes nothing.
                if self.epochs.iter().any(|e| e.key.epoch == KeyEpoch(*epoch)) {
                    for entry in &mut self.epochs {
                        entry.is_current = entry.key.epoch == KeyEpoch(*epoch);
                    }
                }
            }
            KeyCommand::MarkMigrationComplete { epoch } => {
                if let Some(entry) = self
                    .epochs
                    .iter_mut()
                    .find(|e| e.key.epoch == KeyEpoch(*epoch))
                {
                    entry.migration_complete = true;
                }
            }
            // Tenant keys live in the tenant key group, never here.
            KeyCommand::CreateTenant { .. }
            | KeyCommand::RotateTenantKek { .. }
            | KeyCommand::ShredTenant { .. }
            | KeyCommand::ProposeTenantShred { .. }
            | KeyCommand::ProposeTenantShredUnchecked { .. }
            | KeyCommand::ApproveTenantShred { .. }
            | KeyCommand::RespondTenantShred { .. }
            | KeyCommand::ExecuteTenantShred { .. }
            | KeyCommand::SetGroupProfile { .. }
            | KeyCommand::RetireEpochs(_)
            | KeyCommand::CancelRetirement { .. }
            | KeyCommand::StorageSaid { .. }
            | KeyCommand::OwnKey { .. }
            | KeyCommand::DestroyEpochs { .. } => {}
        }
    }
}

/// Raft-ready key store.
///
/// Wraps a deterministic state machine behind `Mutex` for thread-safe
/// access. Commands are appended to a log and applied to the state
/// machine. In production, the log is Raft-replicated; here it's a
/// local `Vec`.
pub struct RaftKeyStore {
    state: Mutex<StateMachine>,
    log: Mutex<Vec<(u64, KeyCommand)>>,
}

impl RaftKeyStore {
    /// Create a new Raft key store with an initial epoch.
    pub fn new() -> Result<Self, KeyManagerError> {
        let store = Self {
            state: Mutex::new(StateMachine::new()),
            log: Mutex::new(Vec::new()),
        };

        // Bootstrap: create initial epoch.
        let mut key_material = [0u8; 32];
        aws_lc_rs::rand::fill(&mut key_material)
            .map_err(|_| KeyManagerError::KeyGenerationFailed)?;

        store.apply_command(KeyCommand::CreateEpoch {
            epoch: 1,
            key_material: key_material.to_vec(),
        });

        // Mark initial epoch migration complete (nothing to migrate).
        store.apply_command(KeyCommand::MarkMigrationComplete { epoch: 1 });

        Ok(store)
    }

    /// Apply a command: append to log and apply to state machine.
    /// Returns the log index assigned to this command.
    #[allow(clippy::needless_pass_by_value)] // cmd is logged + applied; taking by value is clearer
    pub fn apply_command(&self, cmd: KeyCommand) -> u64 {
        let mut log = self.log.lock().lock_or_die("raft_store.log");
        let index = log.len() as u64 + 1;
        log.push((index, cmd.clone()));
        drop(log);

        let mut state = self.state.lock().lock_or_die("raft_store.state");
        state.apply(index, &cmd);
        index
    }

    /// Get a snapshot of the current command log.
    #[must_use]
    pub fn command_log(&self) -> Vec<(u64, KeyCommand)> {
        self.log.lock().lock_or_die("raft_store.log").clone()
    }

    /// Reconstruct a `RaftKeyStore` from a persisted command log.
    /// Does NOT bootstrap — assumes the commands contain the initial epoch.
    pub fn from_commands(
        commands: impl Iterator<Item = (u64, KeyCommand)>,
    ) -> Result<Self, KeyManagerError> {
        let store = Self {
            state: Mutex::new(StateMachine::new()),
            log: Mutex::new(Vec::new()),
        };
        for (idx, cmd) in commands {
            let mut log = store.log.lock().lock_or_die("raft_store.log");
            log.push((idx, cmd.clone()));
            drop(log);

            let mut state = store.state.lock().lock_or_die("raft_store.state");
            state.apply(idx, &cmd);
        }
        Ok(store)
    }

    /// Get the command log length.
    #[must_use]
    pub fn log_length(&self) -> usize {
        self.log.lock().lock_or_die("raft_store.log").len()
    }

    /// Get health status.
    #[must_use]
    pub fn health(&self) -> KeyManagerHealth {
        let state = self.state.lock().lock_or_die("raft_store.state");
        KeyManagerHealth {
            status: state.status,
            epoch_count: state.epochs.len(),
            current_epoch: state
                .epochs
                .iter()
                .find(|e| e.is_current)
                .map(|e| e.key.epoch.0),
        }
    }

    /// Replay the log to rebuild state (e.g., after snapshot restore).
    pub fn replay(&self) {
        let log = self.log.lock().lock_or_die("raft_store.log");
        let mut state = self.state.lock().lock_or_die("raft_store.state");
        *state = StateMachine::new();
        for (index, cmd) in log.iter() {
            state.apply(*index, cmd);
        }
    }
}

#[tonic::async_trait]
impl KeyManagerOps for RaftKeyStore {
    async fn fetch_master_key(
        &self,
        epoch: KeyEpoch,
    ) -> Result<Arc<SystemMasterKey>, KeyManagerError> {
        let state = self.state.lock().lock_or_die("raft_store.state");
        if state.status == KeyManagerStatus::Unavailable {
            return Err(KeyManagerError::Unavailable);
        }
        state
            .epochs
            .iter()
            .find(|e| e.key.epoch == epoch)
            .map(|e| Arc::clone(&e.key))
            .ok_or(KeyManagerError::EpochNotFound(epoch))
    }

    async fn current_epoch(&self) -> Result<KeyEpoch, KeyManagerError> {
        let state = self.state.lock().lock_or_die("raft_store.state");
        if state.status == KeyManagerStatus::Unavailable {
            return Err(KeyManagerError::Unavailable);
        }
        state
            .epochs
            .iter()
            .find(|e| e.is_current)
            .map(|e| e.key.epoch)
            .ok_or(KeyManagerError::Unavailable)
    }

    async fn rotate(&self) -> Result<KeyEpoch, KeyManagerError> {
        // Generate new key material.
        let mut key_material = [0u8; 32];
        aws_lc_rs::rand::fill(&mut key_material)
            .map_err(|_| KeyManagerError::KeyGenerationFailed)?;

        let next_epoch = {
            let state = self.state.lock().lock_or_die("raft_store.state");
            if state.status == KeyManagerStatus::Unavailable {
                return Err(KeyManagerError::Unavailable);
            }
            state
                .epochs
                .iter()
                .map(|e| e.key.epoch.0)
                .max()
                .unwrap_or(0)
                + 1
        };

        self.apply_command(KeyCommand::CreateEpoch {
            epoch: next_epoch,
            key_material: key_material.to_vec(),
        });

        Ok(KeyEpoch(next_epoch))
    }

    async fn mark_migration_complete(&self, epoch: KeyEpoch) -> Result<(), KeyManagerError> {
        {
            let state = self.state.lock().lock_or_die("raft_store.state");
            if !state.epochs.iter().any(|e| e.key.epoch == epoch) {
                return Err(KeyManagerError::EpochNotFound(epoch));
            }
        }
        self.apply_command(KeyCommand::MarkMigrationComplete { epoch: epoch.0 });
        Ok(())
    }

    async fn list_epochs(&self) -> Vec<EpochInfo> {
        let state = self.state.lock().lock_or_die("raft_store.state");
        state
            .epochs
            .iter()
            .map(|e| EpochInfo {
                epoch: e.key.epoch,
                is_current: e.is_current,
                migration_complete: e.migration_complete,
            })
            .collect()
    }
}

impl core::fmt::Debug for RaftKeyStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RaftKeyStore")
            .field("log_length", &self.log_length())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::ChunkId;
    use kiseki_crypto::hkdf::derive_system_dek;

    #[tokio::test]
    async fn bootstrap_creates_epoch_1() {
        let store = RaftKeyStore::new().unwrap_or_else(|_| unreachable!());
        assert_eq!(
            store
                .current_epoch()
                .await
                .unwrap_or_else(|_| unreachable!()),
            KeyEpoch(1)
        );
        assert!(store.fetch_master_key(KeyEpoch(1)).await.is_ok());
    }

    #[tokio::test]
    async fn rotate_via_command_log() {
        let store = RaftKeyStore::new().unwrap_or_else(|_| unreachable!());
        let new_epoch = store.rotate().await.unwrap_or_else(|_| unreachable!());
        assert_eq!(new_epoch, KeyEpoch(2));

        assert!(store.fetch_master_key(KeyEpoch(1)).await.is_ok());
        assert!(store.fetch_master_key(KeyEpoch(2)).await.is_ok());

        assert_eq!(
            store
                .current_epoch()
                .await
                .unwrap_or_else(|_| unreachable!()),
            KeyEpoch(2)
        );

        assert_eq!(store.log_length(), 3);
    }

    #[tokio::test]
    async fn replay_rebuilds_state() {
        let store = RaftKeyStore::new().unwrap_or_else(|_| unreachable!());
        store.rotate().await.unwrap_or_else(|_| unreachable!());
        store
            .mark_migration_complete(KeyEpoch(2))
            .await
            .unwrap_or_else(|_| unreachable!());

        let key_before = store
            .fetch_master_key(KeyEpoch(1))
            .await
            .unwrap_or_else(|_| unreachable!());

        store.replay();

        let key_after = store
            .fetch_master_key(KeyEpoch(1))
            .await
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(key_before.epoch, key_after.epoch);
        assert_eq!(
            store
                .current_epoch()
                .await
                .unwrap_or_else(|_| unreachable!()),
            KeyEpoch(2)
        );

        let epochs = store.list_epochs().await;
        let e2 = epochs.iter().find(|e| e.epoch == KeyEpoch(2));
        assert!(e2.is_some_and(|e| e.migration_complete));
    }

    #[tokio::test]
    async fn hkdf_works_with_raft_store() {
        let store = RaftKeyStore::new().unwrap_or_else(|_| unreachable!());
        let master = store
            .fetch_master_key(KeyEpoch(1))
            .await
            .unwrap_or_else(|_| unreachable!());
        let chunk_id = ChunkId([0xab; 32]);

        let dek1 = derive_system_dek(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
        let dek2 = derive_system_dek(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
        assert_eq!(*dek1, *dek2);
    }

    #[tokio::test]
    async fn idempotent_replay() {
        let store = RaftKeyStore::new().unwrap_or_else(|_| unreachable!());
        store.replay();
        store.replay();
        assert_eq!(store.list_epochs().await.len(), 1);
    }

    #[tokio::test]
    async fn different_epochs_different_keys() {
        let store = RaftKeyStore::new().unwrap_or_else(|_| unreachable!());
        store.rotate().await.unwrap_or_else(|_| unreachable!());

        let chunk_id = ChunkId([0xcc; 32]);
        let key1 = store
            .fetch_master_key(KeyEpoch(1))
            .await
            .unwrap_or_else(|_| unreachable!());
        let key2 = store
            .fetch_master_key(KeyEpoch(2))
            .await
            .unwrap_or_else(|_| unreachable!());

        let dek1 = derive_system_dek(&key1, &chunk_id).unwrap_or_else(|_| unreachable!());
        let dek2 = derive_system_dek(&key2, &chunk_id).unwrap_or_else(|_| unreachable!());
        assert_ne!(*dek1, *dek2);
    }
}
