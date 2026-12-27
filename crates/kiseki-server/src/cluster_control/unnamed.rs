//! A tenant's objects that no name leads to (ADR-059 D1), for its admin: from
//! `ControlService` to the gateway.

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_control::unnamed::{UnnamedObject, UnnamedObjects};
use kiseki_gateway::native::map_gateway_error;
use kiseki_gateway::InMemoryGateway;
use tonic::Status;

/// The control service has judged who calls: the admin of this tenant. It does not
/// pass on whom the certificate names, so the gateway takes them for somebody
/// without an identity, until the decision needs to know (ADR-059 D3, D8).
fn admin_of(tenant: OrgId) -> Requester {
    Requester::unidentified(tenant)
}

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
        let who = admin_of(tenant);
        let listed = self.0.unnamed_objects(&who, namespace, after, limit);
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
        let who = admin_of(tenant);
        let named = self.0.name_unnamed(&who, namespace, id, &name);
        named.await.map_err(map_gateway_error)
    }

    async fn remove(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        id: CompositionId,
    ) -> Result<(), Status> {
        let who = admin_of(tenant);
        let gone = self.0.remove_unnamed(&who, namespace, id);
        gone.await.map_err(map_gateway_error)
    }
}
