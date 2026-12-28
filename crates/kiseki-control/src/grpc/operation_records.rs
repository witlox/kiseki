//! The calls for [`crate::operation_records`]. Only the tenant's own admin has them: a
//! cluster admin who could turn the switches could read a tenant's data without a record.

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::require_tenant_admin;
use super::control_service::{asked_namespace, control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::operation_records::{Parts, RecordsChange, RecordsRegistry};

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
        let reader = self.records_reader.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without KISEKI_DATA_DIR keeps no records")
        })?;
        let parts = reader.read(tenant, asked.from_ms, to_ms).await?;
        Ok(Response::new(parts))
    }
}

#[cfg(test)]
mod tests;
