//! A tenant's objects that no name leads to (ADR-059 D1), for its admin: from
//! `ControlService` to the gateway.

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_control::unnamed::{UnnamedObject, UnnamedObjects};
use kiseki_gateway::native::map_gateway_error;
use kiseki_gateway::InMemoryGateway;
use tonic::Status;

pub(crate) struct Unnamed(pub(crate) Arc<InMemoryGateway>);

#[tonic::async_trait]
impl UnnamedObjects for Unnamed {
    async fn list(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        after: Option<CompositionId>,
        limit: usize,
    ) -> Result<Vec<UnnamedObject>, Status> {
        let listed = self.0.unnamed_objects(tenant, namespace, after, limit);
        let listed = listed.await.map_err(map_gateway_error)?;
        let listed = listed.into_iter().map(|object| UnnamedObject {
            id: object.id,
            size: object.size,
            written_ms: object.written_ms,
        });
        Ok(listed.collect())
    }

    async fn name(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        id: CompositionId,
        name: String,
    ) -> Result<(CompositionId, bool), Status> {
        let named = self.0.name_unnamed(tenant, namespace, id, &name);
        named.await.map_err(map_gateway_error)
    }

    async fn remove(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        id: CompositionId,
    ) -> Result<(), Status> {
        let gone = self.0.remove_unnamed(tenant, namespace, id);
        gone.await.map_err(map_gateway_error)
    }
}
