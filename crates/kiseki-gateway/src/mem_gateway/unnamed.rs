//! Objects that no name leads to (ADR-059 D1). Nobody reaches them: the native
//! API made some before it asked for a name, and each version of an object that
//! was replaced is one. They are acknowledged data, so the tenant's admin may
//! look at the list, give one a name, or remove it, and nobody else may.

use std::collections::HashSet;
use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::Requester;
use kiseki_composition::composition::CompositionOps as _;
use kiseki_composition::error::CompositionError;

use super::kept::kept_until_ms;
use super::{composition_error, composition_missing, same_tenant, InMemoryGateway};
use crate::error::GatewayError;
use crate::ops::{
    GatewayOps as _, ReadRequest, ReadSurface, WriteConditional, WriteRequest, WriteSurface,
};

/// An object that no name leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnnamedObject {
    /// Its id.
    pub id: CompositionId,
    /// In bytes.
    pub size: u64,
    /// When it was written, in milliseconds since 1970. 0: not known.
    pub written_ms: u64,
    /// Another object got its name, so it leaves by itself. Else it never had one.
    pub replaced: bool,
}

/// The largest object that [`InMemoryGateway::name_unnamed`] takes: it is in
/// memory as a whole while it is stored again.
pub const NAMED_AGAIN_MAX: u64 = 256 << 20;

/// These objects have no list that could give anybody a right to them (`I-Acc10`).
fn by_office(who: &Requester) -> Result<(), GatewayError> {
    let admin = who.is_tenant_admin();
    admin.then_some(()).ok_or(GatewayError::AccessDenied)
}

impl InMemoryGateway {
    /// At most `limit` objects of the namespace that no name leads to, by
    /// their ids, those after `after`.
    ///
    /// # Errors
    /// This node cannot tell yet, or the namespace is not the tenant's.
    pub async fn unnamed_objects(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        after: Option<CompositionId>,
        limit: usize,
    ) -> Result<Vec<UnnamedObject>, GatewayError> {
        by_office(who)?;
        self.posix_namespace(who, namespace_id).await?;
        // The rows first: what gets its name after that is not in them, and
        // what loses it has none.
        let store = Arc::clone(&self.compositions);
        // All rows of this node are looked at.
        let rows = tokio::task::spawn_blocking(move || store.list_by_namespace(namespace_id));
        let rows = rows
            .await
            .map_err(|e| GatewayError::Upstream(e.to_string()))?;
        let rows = rows.map_err(|e| composition_error(&e))?;
        let named = self.list_files(who, namespace_id).await?;
        let named: HashSet<_> = named.into_iter().map(|file| file.object).collect();
        let mut unnamed: Vec<_> = rows
            .into_iter()
            .filter(|row| same_tenant(row.tenant_id, who.tenant()) && row.node.is_file())
            .filter(|row| after.is_none_or(|after| row.id.0 > after.0))
            .filter(|row| !named.contains(&row.id))
            .map(|row| UnnamedObject {
                id: row.id,
                size: row.size,
                written_ms: row.node.at_ms,
                replaced: row.node.replaced_by.is_some(),
            })
            .collect();
        unnamed.sort_unstable_by_key(|object| object.id.0);
        unnamed.truncate(limit);
        Ok(unnamed)
    }

    /// Store what is in `id` as a new object with this name, and remove `id`.
    /// Answers the new object, and whether the old one is gone. If it is not,
    /// it is still in the list.
    ///
    /// # Errors
    /// `NotFound`: there is no such object without a name. `PreconditionFailed`:
    /// something has the name. `InvalidArgument`: it is larger than
    /// [`NAMED_AGAIN_MAX`].
    pub async fn name_unnamed(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        id: CompositionId,
        name: &str,
    ) -> Result<(CompositionId, bool), GatewayError> {
        let size = self.unnamed_now(who, namespace_id, id).await?;
        if size > NAMED_AGAIN_MAX {
            return Err(GatewayError::InvalidArgument(format!(
                "the object has {size} bytes; one of more than {NAMED_AGAIN_MAX} cannot be given a name yet"
            )));
        }
        let content = ReadRequest {
            who: who.clone(),
            namespace_id,
            composition_id: id,
            offset: 0,
            length: u64::MAX,
            // The floor was met above. The admin is not shown it (`I-Acc10`).
            surface: ReadSurface::ServersOwn,
        };
        let content = self.read(content).await?;
        let made = WriteRequest {
            who: who.clone(),
            namespace_id,
            data: content.data,
            name: Some(name.to_owned()),
            conditional: Some(WriteConditional::IfNoneMatch),
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: WriteSurface::NameUnnamed,
            continues: None,
            content_type: content.content_type,
        };
        let made = self.write(made).await?.composition_id;
        let gone = self.delete_confirmed(who.tenant(), namespace_id, id, true);
        let gone = match gone.await {
            // Where HIPAA applies it stays, and since when it is over does not change.
            Ok(()) => self.kept_until(namespace_id, id).await?.is_none(),
            // Somebody else removed it.
            Err(GatewayError::NotFound(_)) => true,
            Err(error) => {
                tracing::warn!(%error, object = %id.0, "gateway: an object has a name now, and its nameless copy is still there");
                false
            }
        };
        Ok((made, gone))
    }

    /// Until when the object, which is over, stays where HIPAA applies, in milliseconds since 1970.
    async fn kept_until(
        &self,
        namespace_id: NamespaceId,
        id: CompositionId,
    ) -> Result<Option<u64>, GatewayError> {
        let row = match self.compositions.get(id) {
            Ok(row) => row,
            Err(CompositionError::CompositionNotFound(_)) => return Ok(None),
            Err(e) => return Err(composition_error(&e)),
        };
        let over = row.node.replaced_by.is_some();
        let stays = over && self.keeps_what_ends(namespace_id, row.tenant_id).await;
        Ok(stays.then(|| kept_until_ms(row.node.ended_ms)))
    }

    /// Remove an object that no name leads to. One that never had a name is over then, but stays
    /// where HIPAA applies: the answer says until when, in milliseconds since 1970.
    ///
    /// # Errors
    /// `NotFound`: there is no such object without a name. `InvalidArgument`: it has to stay.
    pub async fn remove_unnamed(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        id: CompositionId,
    ) -> Result<Option<u64>, GatewayError> {
        self.unnamed_now(who, namespace_id, id).await?;
        if let Some(until) = self.kept_until(namespace_id, id).await? {
            let until = until / 1000;
            return Err(GatewayError::InvalidArgument(format!(
                "HIPAA applies to this data: the object has to stay for six years after it was \
                 deleted or replaced, until {until} (seconds since 1970)"
            )));
        }
        self.delete_confirmed(who.tenant(), namespace_id, id, true)
            .await?;
        self.kept_until(namespace_id, id).await
    }

    /// That `id` is an object of the tenant that no name leads to, on a node
    /// that has every change acknowledged before. Answers its size.
    ///
    /// The store is asked once whether it has a name, and nothing is done in
    /// between: an object without one never gets one again, so what is true
    /// then stays true. The name itself is not looked up, for a rename in
    /// between would look as if there were none.
    async fn unnamed_now(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        id: CompositionId,
    ) -> Result<u64, GatewayError> {
        by_office(who)?;
        self.posix_namespace(who, namespace_id).await?;
        self.writable(namespace_id)?;
        let size = match self.compositions.get(id) {
            Ok(row)
                if row.namespace_id == namespace_id
                    && same_tenant(row.tenant_id, who.tenant())
                    && row.node.is_file() =>
            {
                row.size
            }
            Ok(_) | Err(CompositionError::CompositionNotFound(_)) => {
                return Err(composition_missing(id));
            }
            Err(e) => return Err(composition_error(&e)),
        };
        let name = self.compositions.with_storage_locked(|s| s.name_for(id));
        if name.map_err(|e| composition_error(&e.into()))?.is_some() {
            return Err(composition_missing(id));
        }
        Ok(size)
    }
}
