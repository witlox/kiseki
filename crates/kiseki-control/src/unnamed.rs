//! Objects that no name leads to (ADR-059 D1): what `ControlService` needs to
//! list them, give one a name, or remove it. The server implements it over the
//! gateway.

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::Requester;
use tonic::Status;

/// How many objects are listed at once, at most.
pub const MAX_LISTED: usize = 1000;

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

/// A tenant's objects that no name leads to. `admin` is the tenant's, and the caller has
/// checked that.
#[tonic::async_trait]
pub trait UnnamedObjects: Send + Sync {
    /// At most `limit` of the namespace, by id, those after `after`.
    ///
    /// # Errors
    /// The namespace is not the tenant's, or this node cannot tell yet.
    async fn list(
        &self,
        admin: &Requester,
        namespace: NamespaceId,
        after: Option<CompositionId>,
        limit: usize,
    ) -> Result<Vec<UnnamedObject>, Status>;

    /// Give the content of `id` the name `name`, which nothing may have. The
    /// object that has it now, and whether `id` is gone.
    ///
    /// # Errors
    /// No such object without a name, the name is taken, or not confirmed.
    async fn name(
        &self,
        admin: &Requester,
        namespace: NamespaceId,
        id: CompositionId,
        name: String,
    ) -> Result<(CompositionId, bool), Status>;

    /// Remove `id`. If it has to stay all the same: until when, in milliseconds since 1970.
    ///
    /// # Errors
    /// No such object without a name, or not confirmed.
    async fn remove(
        &self,
        admin: &Requester,
        namespace: NamespaceId,
        id: CompositionId,
    ) -> Result<Option<u64>, Status>;
}
