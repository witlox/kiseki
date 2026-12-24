//! NFS gateway (ADR-013).
//!
//! NFSv4.1 server translating POSIX operations to `GatewayOps`.
//! Full implementation requires an NFS protocol library; this provides
//! the domain-level read/write path.

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};

use crate::error::GatewayError;
use crate::ops::{GatewayOps, ReadRequest, WriteRequest};

/// NFS READ request.
#[derive(Clone, Copy, Debug)]
pub struct NfsReadRequest {
    /// Tenant (from mTLS certificate).
    pub tenant_id: OrgId,
    /// Namespace (NFS export).
    pub namespace_id: NamespaceId,
    /// File handle (mapped to composition ID).
    pub composition_id: CompositionId,
    /// Byte offset.
    pub offset: u64,
    /// Byte count.
    pub count: u32,
    /// `Posix` waits for the I-V3 read floor; `PosixFloorMet` means the caller
    /// already met it (an `NFSv4` COMPOUND checks it once, before its first
    /// reading or mutating op).
    pub surface: crate::ops::ReadSurface,
}

/// NFS READ response.
#[derive(Clone, Debug)]
pub struct NfsReadResponse {
    /// Data bytes.
    pub data: Vec<u8>,
    /// Whether EOF was reached.
    pub eof: bool,
}

/// NFS WRITE request.
#[derive(Clone, Debug)]
pub struct NfsWriteRequest {
    /// Tenant.
    pub tenant_id: OrgId,
    /// Namespace (NFS export).
    pub namespace_id: NamespaceId,
    /// Data to write.
    pub data: Vec<u8>,
    /// Optional comp-id override. The NFS flush-on-COMMIT path supplies
    /// the placeholder UUID it minted at CREATE time so the resulting
    /// composition is stored under that id end-to-end — cross-protocol
    /// readers (S3 GET on `bucket/{uuid}`) can then find it.
    pub comp_id_override: Option<CompositionId>,
    /// Optional POSIX name (#127). When set, the name rides the Create
    /// delta's name field so it replicates to every node's name index
    /// via the hydrator — exactly how S3 PUT binds a key. Without this
    /// the name lived only in the writer node's in-memory `dir_index`,
    /// so a LOOKUP on another node (or after restart) couldn't resolve
    /// it and reads came back empty.
    pub name: Option<String>,
}

/// NFS WRITE response.
#[derive(Clone, Debug)]
pub struct NfsWriteResponse {
    /// Bytes written.
    pub count: u32,
    /// Composition ID of the written file.
    pub composition_id: CompositionId,
}

/// NFS gateway — translates NFS operations to `GatewayOps`.
pub struct NfsGateway<G: GatewayOps> {
    inner: G,
}

impl<G: GatewayOps> NfsGateway<G> {
    /// Create a new NFS gateway wrapping a `GatewayOps` implementation.
    #[must_use]
    pub fn new(inner: G) -> Self {
        Self { inner }
    }

    /// Force what this server still holds back to disk (see
    /// [`GatewayOps::fsync_pending`]).
    ///
    /// # Errors
    /// Whatever the stores report.
    pub async fn fsync_pending(&self) -> Result<(), GatewayError> {
        self.inner.fsync_pending().await
    }

    /// I-V3: the POSIX read floor for `namespace_id` (see
    /// [`GatewayOps::posix_read_floor`]).
    ///
    /// # Errors
    /// `ServiceUnavailable` when the floor is not reached in time.
    pub async fn posix_read_floor(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        self.inner.posix_read_floor(namespace_id).await
    }

    /// I-L7: see [`GatewayOps::names_readable`].
    ///
    /// # Errors
    /// `ServiceUnavailable` or `TenantShredded`.
    pub async fn names_readable(&self, namespace_id: NamespaceId) -> Result<(), GatewayError> {
        self.inner.names_readable(namespace_id).await
    }

    /// NFS READ — reads from a file handle at a given offset.
    pub async fn read(&self, req: NfsReadRequest) -> Result<NfsReadResponse, GatewayError> {
        let read_resp = self
            .inner
            .read(ReadRequest {
                tenant_id: req.tenant_id,
                namespace_id: req.namespace_id,
                composition_id: req.composition_id,
                offset: req.offset,
                length: u64::from(req.count),
                surface: req.surface,
            })
            .await?;

        Ok(NfsReadResponse {
            data: read_resp.data,
            eof: read_resp.eof,
        })
    }

    /// NFS WRITE — writes data to a new file.
    #[allow(clippy::cast_possible_truncation)]
    pub async fn write(&self, req: NfsWriteRequest) -> Result<NfsWriteResponse, GatewayError> {
        let write_resp = self
            .inner
            .write(WriteRequest {
                tenant_id: req.tenant_id,
                namespace_id: req.namespace_id,
                data: req.data,
                // #127: ride the name into the Create delta's name field
                // so it replicates to every node's name index (hydrator
                // name_ops), the same path S3 PUT uses. The node-local
                // `dir_index` in NfsContext stays as a fast local cache;
                // this is what makes a name resolvable cluster-wide.
                name: req.name,
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                forwarded_from_node: None,
                comp_id_override: req.comp_id_override,
                tier: None,
                // ADR-047: NFS is POSIX close-to-open (ADR-013) — NEVER
                // decoupled; always takes the synchronous commit path.
                surface: crate::ops::WriteSurface::Nfs,
                // #146 — only the pNFS DS COMMIT path chains; this
                // surface (NFSv4 MDS flush-on-CLOSE, NFSv3) always
                // writes the full buffer in one shot.
                base_composition_id: None,
                base_bytes: 0,
            })
            .await?;

        Ok(NfsWriteResponse {
            count: write_resp.bytes_written as u32,
            composition_id: write_resp.composition_id,
        })
    }

    /// List compositions in a namespace (Phase 15c.3 — drives the
    /// NFS LOOKUP-by-UUID + READDIR enumeration paths). Returns
    /// `(composition_id, size)` pairs for compositions that belong
    /// to the requested tenant.
    pub async fn list(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<Vec<(kiseki_common::ids::CompositionId, u64)>, GatewayError> {
        self.inner.list(tenant_id, namespace_id).await
    }
    /// The size of one composition; see `GatewayOps::object_size`.
    pub async fn object_size(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
    ) -> Result<Option<u64>, GatewayError> {
        self.inner
            .object_size(tenant_id, namespace_id, composition_id)
            .await
    }

    /// See [`GatewayOps::node`].
    ///
    /// # Errors
    /// The store or the tenant's key cannot answer.
    pub async fn node(
        &self,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        id: CompositionId,
    ) -> Result<Option<crate::ops::NodeInfo>, GatewayError> {
        self.inner.node(tenant_id, namespace_id, id).await
    }

    /// See [`GatewayOps::create_node`].
    ///
    /// # Errors
    /// `AlreadyExists`: the name is taken.
    pub async fn create_node(
        &self,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        name: &str,
        node: kiseki_composition::node::NodeCreate,
    ) -> Result<CompositionId, GatewayError> {
        self.inner
            .create_node(tenant_id, namespace_id, name, node)
            .await
    }

    /// See [`GatewayOps::current_name`].
    ///
    /// # Errors
    /// `ServiceUnavailable`: the read floor is not met yet.
    pub async fn current_name(
        &self,
        tenant_id: OrgId,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
        surface: crate::ops::ReadSurface,
    ) -> Result<Option<String>, GatewayError> {
        self.inner
            .current_name(tenant_id, namespace_id, composition_id, surface)
            .await
    }

    /// Resolve a POSIX name via the **replicated** name index (#127).
    /// The cross-node / post-restart LOOKUP fallback when this node's
    /// in-memory `dir_index` misses — reads the local store the hydrator
    /// keeps current from Create-delta `name_ops`. Mirrors
    /// `GatewayOps::lookup_object_by_name`.
    pub async fn lookup_name(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<Option<kiseki_common::ids::CompositionId>, GatewayError> {
        self.inner.lookup_node(tenant_id, namespace_id, name).await
    }

    /// Enumerate replicated `(name, composition_id, size)` bindings for
    /// READDIR (#127) — named entries every node sees, not just the
    /// writer's node-local `dir_index`. Mirrors `GatewayOps::list_named`.
    pub async fn list_names(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
    ) -> Result<Vec<(String, kiseki_common::ids::CompositionId, u64)>, GatewayError> {
        self.inner.list_nodes(tenant_id, namespace_id).await
    }

    /// Mirrors `GatewayOps::rename_object`.
    pub async fn rename(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .rename_object(tenant_id, namespace_id, composition_id, old_name, new_name)
            .await
    }

    /// Mirrors `GatewayOps::delete_by_name`.
    pub async fn delete_name(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        name: &str,
    ) -> Result<bool, GatewayError> {
        self.inner
            .delete_by_name(tenant_id, namespace_id, name)
            .await
    }

    /// GH #36: NFS REMOVE delegates here so the composition is
    /// actually deleted and chunk refcounts decremented. Pre-fix the
    /// NFS path only dropped the dir-index binding, leaving every
    /// composition (and its chunks) live in the chunk store forever.
    pub async fn delete(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        composition_id: kiseki_common::ids::CompositionId,
    ) -> Result<(), GatewayError> {
        self.inner
            .delete(tenant_id, namespace_id, composition_id)
            .await
    }

    /// Mirrors `GatewayOps::delete_node`.
    pub async fn delete_node(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        namespace_id: kiseki_common::ids::NamespaceId,
        id: kiseki_common::ids::CompositionId,
        name: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .delete_node(tenant_id, namespace_id, id, name)
            .await
    }
}
