//! What a tenant's admin says about the records of its data operations (`I-NG7`, ADR-009
//! amendment of 2026-12-28): the server implements this over the control-plane Raft.

use kiseki_common::ids::{NamespaceId, OrgId};
use serde::{Deserialize, Serialize};
use tonic::Status;

/// One switch, and what it is set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordsChange {
    /// Backpressure mode: nothing is done before the audit log has a record of it, and what
    /// cannot be recorded is refused.
    First(bool),
    /// Every read, listing and lookup of the tenant is recorded.
    Reads(bool),
    /// Those in one namespace are.
    ReadsIn(NamespaceId, bool),
}

/// What holds for a tenant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordsSettings {
    /// See [`RecordsChange::First`].
    pub first: bool,
    /// See [`RecordsChange::Reads`].
    pub reads: bool,
    /// See [`RecordsChange::ReadsIn`]: those that are on.
    pub reads_in: Vec<NamespaceId>,
    /// The tenant has a HIPAA tag: its reads are recorded whatever the switches say.
    pub hipaa: bool,
}

/// The records themselves, part by part.
pub type Parts = tonic::codegen::BoxStream<kiseki_proto::v1::OperationRecordsPart>;

/// Where the records are. Every node can read them.
#[tonic::async_trait]
pub trait RecordsReader: Send + Sync {
    /// The records of `tenant` of requests that ended at `from_ms` or later and before `to_ms`.
    ///
    /// # Errors
    /// `UNAVAILABLE`: the audit log or the tenant's keys are not to be had now. The same can
    /// come as the last part.
    async fn read(&self, tenant: OrgId, from_ms: u64, to_ms: u64) -> Result<Parts, Status>;
}

/// Where the switches are.
#[tonic::async_trait]
pub trait RecordsRegistry: Send + Sync {
    /// Whether this node can turn one now. Asked before anything is written to the audit log.
    ///
    /// # Errors
    /// [`crate::access_keys::NOT_LEADER`]; `UNAVAILABLE` if nobody leads.
    async fn ready(&self) -> Result<(), Status>;

    /// What holds for `tenant` now.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell.
    async fn settings(&self, tenant: OrgId) -> Result<RecordsSettings, Status>;

    /// Turns one switch of `tenant`. The same again changes nothing.
    ///
    /// # Errors
    /// The tenant has no such namespace; the control plane did not confirm the change.
    async fn change(&self, tenant: OrgId, change: RecordsChange) -> Result<(), Status>;
}
