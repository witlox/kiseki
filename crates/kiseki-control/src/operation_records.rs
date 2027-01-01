//! What a tenant's admin says about the records of its data operations (`I-NG7`, ADR-009
//! amendment of 2026-12-28): the server implements this over the control-plane Raft.

use kiseki_common::ids::{NamespaceId, NodeId, OrgId};
use kiseki_proto::v1 as pb;
use serde::{Deserialize, Serialize};
use tonic::Status;
use uuid::Uuid;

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

/// Who keeps the keys of tenants.
#[tonic::async_trait]
pub trait DestroyedKeys: Send + Sync {
    /// Whether the key of `tenant` was destroyed, which is for good.
    ///
    /// # Errors
    /// `UNAVAILABLE`: nobody could tell.
    async fn is_destroyed(&self, tenant: OrgId) -> Result<bool, Status>;
}

/// Where the records are. Every node can read them.
#[tonic::async_trait]
pub trait RecordsReader: Send + Sync {
    /// The records of `tenant` of requests that ended at `from_ms` or later and before `to_ms`.
    ///
    /// # Errors
    /// `UNAVAILABLE`: the audit log or the tenant's keys are not to be had now. The same can
    /// come as the last part.
    async fn read(&self, tenant: OrgId, from_ms: u64, to_ms: u64) -> Result<Parts, Status>;

    /// What the receiver of its pipeline has not confirmed.
    ///
    /// # Errors
    /// Like [`Self::read`]. `FAILED_PRECONDITION`: it has no pipeline.
    async fn fetch(&self, tenant: OrgId, events: bool) -> Result<Parts, Status>;
}

/// How long records are kept, and how much of a node's capacity they may take (`I-A8`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordLimits {
    /// `None`: of every node that has none of its own.
    pub node: Option<NodeId>,
    /// In milliseconds. `None` leaves it as it is.
    pub kept_ms: Option<u64>,
    /// In millionths. `None` leaves it as it is.
    pub share_ppm: Option<u64>,
    /// How long the audit log keeps its own events, in milliseconds: the cluster's only.
    pub events_kept_ms: Option<u64>,
}

/// Who holds a tenant's records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordHolder {
    /// The tenant's own admin.
    Tenant,
    /// A cluster admin.
    Cluster,
}

/// Where it is kept when records leave: the audit log itself.
#[tonic::async_trait]
pub trait RecordsKeeper: Send + Sync {
    /// The cluster's, and those of nodes that have their own.
    ///
    /// # Errors
    /// `UNAVAILABLE`: the audit log does not answer.
    async fn limits(&self) -> Result<Vec<RecordLimits>, Status>;

    /// Sets them. A lower one counts only for records that are made from now on.
    ///
    /// # Errors
    /// `INVALID_ARGUMENT`: too low or too high. `UNAVAILABLE`: the audit log did not say that
    /// it has them.
    async fn set_limits(&self, to: RecordLimits) -> Result<(), Status>;

    /// Who holds the records of `tenant`.
    ///
    /// # Errors
    /// Like [`Self::limits`].
    async fn held(&self, tenant: OrgId) -> Result<kiseki_proto::v1::RecordHold, Status>;

    /// `by` holds the records of `tenant`, or does not any more.
    ///
    /// # Errors
    /// `UNAVAILABLE`: the audit log did not say that it is so.
    async fn hold(&self, tenant: OrgId, by: RecordHolder, on: bool) -> Result<(), Status>;

    /// The pipeline of `tenant`.
    ///
    /// # Errors
    /// Like [`Self::limits`].
    async fn pipeline(&self, tenant: OrgId) -> Result<pb::RecordPipeline, Status>;

    /// `tenant` has a pipeline, or has none any more.
    ///
    /// # Errors
    /// Like [`Self::hold`].
    async fn set_pipeline(&self, tenant: OrgId, on: bool) -> Result<(), Status>;

    /// The receiver, who is called `by`, has these. Gives the nodes for which that holds, and
    /// whether it does for the events.
    ///
    /// # Errors
    /// Like [`Self::hold`].
    async fn confirm(
        &self,
        tenant: OrgId,
        fetched: Vec<pb::RecordsFetched>,
        events: Option<pb::EventsFetched>,
        by: String,
    ) -> Result<(Vec<u64>, bool), Status>;

    /// The receiver goes on without a segment.
    ///
    /// # Errors
    /// `NOT_FOUND`: there is none, or no pipeline. Else like [`Self::hold`].
    async fn give_up(&self, tenant: OrgId, node: NodeId, segment: Uuid) -> Result<(), Status>;

    /// How much waits for the receivers of all tenants.
    ///
    /// # Errors
    /// Like [`Self::limits`].
    async fn waiting(&self) -> Result<Vec<pb::list_waiting_records_response::Waiting>, Status>;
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
