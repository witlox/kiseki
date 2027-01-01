//! The calls for [`crate::operation_records`]. Only the tenant's own admin has most of them: a
//! cluster admin who could turn the switches could read a tenant's data without a record. Some are
//! for the receiver of the records as well, some for a cluster admin.

use std::sync::Arc;

use kiseki_common::ids::{NodeId, OrgId};
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::authz::{
    extract_role, require_admin, require_receiver, require_tenant_admin, CallerRole,
};
use super::control_service::{asked_namespace, control_actor, org_id_of, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::operation_records::{
    Parts, RecordHolder, RecordLimits, RecordsChange, RecordsKeeper, RecordsReader, RecordsRegistry,
};

/// Whose records are meant, and as whom it is asked.
#[allow(clippy::result_large_err)]
fn held_by<T>(
    request: &Request<T>,
    tenant: Option<&pb::OrgId>,
) -> Result<(OrgId, RecordHolder), Status> {
    let named = tenant.map(|t| {
        let not_one = || Status::invalid_argument("tenant_id must be a tenant's id");
        // What the cluster has there is no tenant's: every hold keeps it.
        let tenant = org_id_of(&t.value).filter(|t| *t != OrgId::CLUSTER);
        tenant.ok_or_else(not_one)
    });
    let named = named.transpose()?;
    if extract_role(request) == CallerRole::ClusterAdmin {
        let whose = || Status::invalid_argument("a cluster admin names the tenant");
        return Ok((named.ok_or_else(whose)?, RecordHolder::Cluster));
    }
    let tenant = require_tenant_admin(request)?;
    if named.is_some_and(|named| named != tenant) {
        let why = "a tenant's admin does this for the records of the own tenant only";
        return Err(Status::permission_denied(why));
    }
    Ok((tenant, RecordHolder::Tenant))
}

impl ControlGrpc {
    async fn ready_records(&self) -> Result<Arc<dyn RecordsRegistry>, Status> {
        let registry = self.operation_records.as_ref().ok_or_else(|| {
            Status::failed_precondition(
                "a server without a control-plane group has no settings for its records",
            )
        })?;
        registry.ready().await?;
        Ok(Arc::clone(registry))
    }

    pub(super) async fn records_settings(
        &self,
        request: Request<pb::GetOperationRecordsRequest>,
    ) -> Result<Response<pb::GetOperationRecordsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let settings = self.ready_records().await?.settings(tenant).await?;
        let reads_in = settings.reads_in.iter();
        let reads_in = reads_in.map(|ns| pb::NamespaceId {
            value: ns.0.to_string(),
        });
        Ok(Response::new(pb::GetOperationRecordsResponse {
            first: settings.first,
            reads: settings.reads,
            reads_in: reads_in.collect(),
            hipaa: settings.hipaa,
        }))
    }

    pub(super) async fn change_records(
        &self,
        request: Request<pb::SetOperationRecordsRequest>,
    ) -> Result<Response<pb::SetOperationRecordsResponse>, Status> {
        use pb::set_operation_records_request::What;
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let change = match request.into_inner().what {
            Some(What::First(on)) => RecordsChange::First(on),
            Some(What::Reads(on)) => RecordsChange::Reads(on),
            Some(What::ReadsIn(of)) => {
                RecordsChange::ReadsIn(asked_namespace(of.namespace_id.as_ref())?, of.on)
            }
            None => return Err(Status::invalid_argument("no switch is named")),
        };
        let recorder = Arc::clone(self.require_audit("SetOperationRecords")?);
        let registry = self.ready_records().await?;
        let action = ControlAuditAction::ChangeOperationRecords { tenant, change };
        let done = audited(recorder, actor, action, move || async move {
            registry.change(tenant, change).await
        });
        done.await?;
        Ok(Response::new(pb::SetOperationRecordsResponse {}))
    }

    pub(super) async fn read_records(
        &self,
        request: Request<pb::ReadOperationRecordsRequest>,
    ) -> Result<Response<Parts>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let asked = request.into_inner();
        let to_ms = if asked.to_ms == 0 {
            u64::MAX
        } else {
            asked.to_ms
        };
        let parts = self.reader()?.read(tenant, asked.from_ms, to_ms).await?;
        Ok(Response::new(parts))
    }

    #[allow(clippy::result_large_err)]
    fn reader(&self) -> Result<&Arc<dyn RecordsReader>, Status> {
        self.records_reader.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without KISEKI_DATA_DIR keeps no records")
        })
    }

    #[allow(clippy::result_large_err)]
    fn keeper(&self) -> Result<&Arc<dyn RecordsKeeper>, Status> {
        self.records_keeper.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without KISEKI_DATA_DIR keeps no records")
        })
    }

    pub(super) async fn record_limits(
        &self,
        request: Request<pb::GetRecordLimitsRequest>,
    ) -> Result<Response<pb::GetRecordLimitsResponse>, Status> {
        require_admin(&request)?;
        let limits = self.keeper()?.limits().await?;
        let limits = limits.into_iter().map(|of| pb::RecordLimits {
            node_id: of.node.map(|node| node.0),
            kept_ms: of.kept_ms,
            share_ppm: of.share_ppm,
            events_kept_ms: of.events_kept_ms,
        });
        let limits = limits.collect();
        Ok(Response::new(pb::GetRecordLimitsResponse { limits }))
    }

    pub(super) async fn change_record_limits(
        &self,
        request: Request<pb::SetRecordLimitsRequest>,
    ) -> Result<Response<pb::SetRecordLimitsResponse>, Status> {
        require_admin(&request)?;
        let actor = control_actor(&request);
        let to = request.into_inner().limits.unwrap_or_default();
        let to = RecordLimits {
            node: to.node_id.map(NodeId),
            kept_ms: to.kept_ms,
            share_ppm: to.share_ppm,
            events_kept_ms: to.events_kept_ms,
        };
        let of_records = to.kept_ms.is_some() || to.share_ppm.is_some();
        if to.events_kept_ms.is_some() {
            // Two changes could be carried out by half.
            if of_records || to.node.is_some() {
                return Err(Status::invalid_argument(
                    "how long the log's own events are kept is set by itself, for the cluster",
                ));
            }
        } else if !of_records {
            return Err(Status::invalid_argument("no limit is named"));
        }
        let recorder = Arc::clone(self.require_audit("SetRecordLimits")?);
        let keeper = Arc::clone(self.keeper()?);
        // One node writes these records (`I-A7`): the control plane's leader.
        self.ready_records().await?;
        let action = ControlAuditAction::ChangeRecordLimits(to);
        audited(recorder, actor, action, move || async move {
            keeper.set_limits(to).await
        })
        .await?;
        Ok(Response::new(pb::SetRecordLimitsResponse {}))
    }

    pub(super) async fn record_hold(
        &self,
        request: Request<pb::GetRecordHoldRequest>,
    ) -> Result<Response<pb::RecordHold>, Status> {
        let (tenant, _) = held_by(&request, request.get_ref().tenant_id.as_ref())?;
        Ok(Response::new(self.keeper()?.held(tenant).await?))
    }

    pub(super) async fn change_record_hold(
        &self,
        request: Request<pb::SetRecordHoldRequest>,
    ) -> Result<Response<pb::RecordHold>, Status> {
        let (tenant, by) = held_by(&request, request.get_ref().tenant_id.as_ref())?;
        let on = request.get_ref().on;
        let actor = control_actor(&request);
        let recorder = Arc::clone(self.require_audit("SetRecordHold")?);
        let keeper = Arc::clone(self.keeper()?);
        self.ready_records().await?;
        let action = ControlAuditAction::HoldRecords { tenant, by, on };
        let done = Arc::clone(&keeper);
        audited(recorder, actor, action, move || async move {
            done.hold(tenant, by, on).await
        })
        .await?;
        // Asked after it holds: what it covers cannot leave any more.
        let held = keeper.held(tenant).await.map_err(|why| {
            let is = if on { "on" } else { "off" };
            let why = why.message();
            Status::unavailable(format!(
                "the hold is {is}, but what it covers is not known: {why}"
            ))
        })?;
        Ok(Response::new(held))
    }
}

/// A tenant whose receiver came within a week is not gone, whatever became of its key.
const STILL_THERE_MS: u64 = 7 * 24 * 3600 * 1000;

fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// More nodes than any cluster has.
const FETCHED_MAX: usize = 4096;

/// The pipeline (ADR-009 §7). It is the tenant's: a cluster admin who could turn it off could let records
/// leave that the tenant never had (`I-T4`). They may once the tenant's key is destroyed.
impl ControlGrpc {
    pub(super) async fn record_pipeline(
        &self,
        request: Request<pb::GetRecordPipelineRequest>,
    ) -> Result<Response<pb::RecordPipeline>, Status> {
        let tenant = require_receiver(&request)?;
        Ok(Response::new(self.keeper()?.pipeline(tenant).await?))
    }

    pub(super) async fn change_record_pipeline(
        &self,
        request: Request<pb::SetRecordPipelineRequest>,
    ) -> Result<Response<pb::RecordPipeline>, Status> {
        let (tenant, by) = held_by(&request, request.get_ref().tenant_id.as_ref())?;
        let on = request.get_ref().on;
        let actor = control_actor(&request);
        let recorder = Arc::clone(self.require_audit("SetRecordPipeline")?);
        let keeper = Arc::clone(self.keeper()?);
        self.ready_records().await?;
        let for_cluster = by == RecordHolder::Cluster;
        if for_cluster {
            self.may_end_for(tenant, on, &keeper).await?;
        }
        let action = ControlAuditAction::SetRecordPipeline { tenant, on };
        let done = Arc::clone(&keeper);
        audited(recorder, actor, action, move || async move {
            done.set_pipeline(tenant, on).await
        })
        .await?;
        if for_cluster {
            // How far it was, and who of the tenant fetched, is the tenant's.
            return Ok(Response::new(pb::RecordPipeline::default()));
        }
        let now = keeper.pipeline(tenant).await.map_err(|why| {
            let is = if on { "on" } else { "off" };
            let why = why.message();
            Status::unavailable(format!("the pipeline is {is}; more is not known: {why}"))
        })?;
        Ok(Response::new(now))
    }

    /// A cluster admin ends a pipeline only if there is one and nobody is left whose it is: the
    /// tenant's key is destroyed, which is for good, and no receiver has come for a week. A refusal
    /// does not say whether a tenant that is there has a pipeline.
    async fn may_end_for(
        &self,
        tenant: OrgId,
        on: bool,
        keeper: &Arc<dyn RecordsKeeper>,
    ) -> Result<(), Status> {
        if on {
            return Err(Status::permission_denied(
                "only the tenant's admin turns the pipeline of its records on (I-T4)",
            ));
        }
        // First this: who asks for the keys of a tenant that never had any makes them.
        let not_so = || {
            Status::failed_precondition(
                "a cluster admin turns off the pipeline of a tenant whose key is destroyed (I-T4): \
                 this one still has its key, or has no pipeline",
            )
        };
        let now = keeper.pipeline(tenant).await?;
        if !now.on {
            return Err(not_so());
        }
        let keys = self.destroyed_keys.as_ref();
        let keys = keys.ok_or_else(|| Status::unimplemented("this server knows no tenant keys"))?;
        if !keys.is_destroyed(tenant).await? {
            return Err(not_so());
        }
        // A clock that is behind refuses too.
        if now.last_ms > 0 && now_ms().saturating_sub(now.last_ms) < STILL_THERE_MS {
            return Err(Status::failed_precondition(
                "the tenant's key is destroyed, but its receiver has fetched records in the last 7 days: \
                 try again when none has come for that long",
            ));
        }
        Ok(())
    }

    pub(super) async fn fetch_records(
        &self,
        request: Request<pb::FetchOperationRecordsRequest>,
    ) -> Result<Response<Parts>, Status> {
        let tenant = require_receiver(&request)?;
        let events = request.into_inner().events;
        Ok(Response::new(self.reader()?.fetch(tenant, events).await?))
    }

    /// It has no record in the audit log, where one a minute would push out what others did: the
    /// pipeline says who confirmed last.
    pub(super) async fn confirm_records(
        &self,
        request: Request<pb::ConfirmOperationRecordsRequest>,
    ) -> Result<Response<pb::ConfirmOperationRecordsResponse>, Status> {
        let tenant = require_receiver(&request)?;
        let by = control_actor(&request);
        let pb::ConfirmOperationRecordsRequest { fetched, events } = request.into_inner();
        if fetched.len() > FETCHED_MAX {
            return Err(Status::invalid_argument("only the last one of each node"));
        }
        let confirmed = self.keeper()?.confirm(tenant, fetched, events, by).await;
        let (node_ids, events) = confirmed?;
        Ok(Response::new(pb::ConfirmOperationRecordsResponse {
            node_ids,
            events,
        }))
    }

    pub(super) async fn give_records_up(
        &self,
        request: Request<pb::GiveUpRecordsRequest>,
    ) -> Result<Response<pb::GiveUpRecordsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let asked = request.into_inner();
        let segment = Uuid::parse_str(&asked.segment)
            .map_err(|_| Status::invalid_argument("segment must be the id of one"))?;
        let node = NodeId(asked.node_id);
        let recorder = Arc::clone(self.require_audit("GiveUpRecords")?);
        let keeper = Arc::clone(self.keeper()?);
        self.ready_records().await?;
        let action = ControlAuditAction::GiveUpRecords {
            tenant,
            node,
            segment,
        };
        audited(recorder, actor, action, move || async move {
            keeper.give_up(tenant, node, segment).await
        })
        .await?;
        Ok(Response::new(pb::GiveUpRecordsResponse {}))
    }

    pub(super) async fn waiting_records(
        &self,
        request: Request<pb::ListWaitingRecordsRequest>,
    ) -> Result<Response<pb::ListWaitingRecordsResponse>, Status> {
        require_admin(&request)?;
        let waiting = self.keeper()?.waiting().await?;
        Ok(Response::new(pb::ListWaitingRecordsResponse { waiting }))
    }
}

#[cfg(test)]
mod tests;
