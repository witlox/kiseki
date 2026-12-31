//! NFS gateway (ADR-013).
//!
//! NFSv4.1 server translating POSIX operations to `GatewayOps`.
//! Full implementation requires an NFS protocol library; this provides
//! the domain-level read/write path.

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::view::View;
use kiseki_common::rights::{Requester, Rights};

use kiseki_composition::room::Room;
use kiseki_log::maintenance::Taken;

use crate::error::GatewayError;
use crate::ops::{FileList, GatewayOps, NewRights, ReadRequest, WriteRequest};

/// NFS READ request.
#[derive(Clone, Debug)]
pub struct NfsReadRequest {
    /// Who asks.
    pub who: Requester,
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
    /// Who asks.
    pub who: Requester,
    /// Namespace (NFS export).
    pub namespace_id: NamespaceId,
    /// Data to write.
    pub data: Vec<u8>,
    /// The id to store it under: a flush that had no answer is sent again.
    pub comp_id_override: Option<CompositionId>,
    /// Optional POSIX name (#127). When set, the name rides the Create
    /// delta's name field so it replicates to every node's name index
    /// via the hydrator — exactly how S3 PUT binds a key.
    pub name: Option<String>,
    /// See [`WriteRequest::continues`].
    pub continues: Option<crate::ops::NextVersion>,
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
                who: req.who.clone(),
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

    /// See [`GatewayOps::take_edit`].
    pub(crate) fn take_edit(
        &self,
        who: &Requester,
        file: CompositionId,
    ) -> Result<Option<Taken>, GatewayError> {
        self.inner.take_edit(who, file)
    }

    /// See [`GatewayOps::room_for_file`].
    pub(crate) async fn room_for_file(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        room: Option<Arc<Room>>,
        stored: u64,
        len: u64,
    ) -> Result<Option<Arc<Room>>, GatewayError> {
        let room = self
            .inner
            .room_for_file(who, namespace_id, room, stored, len);
        room.await
    }

    /// NFS WRITE — writes data to a new file.
    #[allow(clippy::cast_possible_truncation)]
    pub async fn write(&self, req: NfsWriteRequest) -> Result<NfsWriteResponse, GatewayError> {
        let write_resp = self
            .inner
            .write(WriteRequest {
                who: req.who.clone(),
                namespace_id: req.namespace_id,
                data: req.data,
                // #127: ride the name into the Create delta's name field
                // so it replicates to every node's name index (hydrator
                // name_ops), the same path S3 PUT uses.
                name: req.name,
                conditional: None,
                workflow_ref: None,
                idempotency_key: None,
                comp_id_override: req.comp_id_override,
                tier: None,
                // ADR-047: NFS is POSIX close-to-open (ADR-013) — NEVER
                // decoupled; always takes the synchronous commit path.
                surface: crate::ops::WriteSurface::Nfs,
                continues: req.continues,
                content_type: None,
            })
            .await?;

        Ok(NfsWriteResponse {
            count: write_resp.bytes_written as u32,
            composition_id: write_resp.composition_id,
        })
    }

    /// See [`GatewayOps::file_now`].
    ///
    /// # Errors
    /// The store or the tenant's key cannot answer.
    pub async fn file_now(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: crate::ops::FileRef<'_>,
        surface: crate::ops::ReadSurface,
        tells: crate::ops::Tells,
    ) -> Result<Option<crate::ops::FileNow>, GatewayError> {
        let now = self
            .inner
            .file_now(who, namespace_id, which, surface, tells);
        now.await
    }

    /// See [`GatewayOps::file_rights`].
    ///
    /// # Errors
    /// `AccessDenied`, or this node cannot answer.
    pub async fn file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: crate::ops::FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        self.inner.file_rights(who, namespace_id, which).await
    }

    /// See [`GatewayOps::file_list`].
    ///
    /// # Errors
    /// `AccessDenied`, or this node cannot answer.
    pub async fn file_list(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: crate::ops::FileRef<'_>,
    ) -> Result<Option<FileList>, GatewayError> {
        self.inner.file_list(who, namespace_id, which).await
    }

    /// See [`GatewayOps::change_file_rights`].
    ///
    /// # Errors
    /// As there.
    pub async fn change_file_rights(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        which: crate::ops::FileRef<'_>,
        new: NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<crate::ops::RightsChange, GatewayError> {
        self.inner
            .change_file_rights(who, namespace_id, which, new, request)
            .await
    }

    /// See [`GatewayOps::list_directory`].
    ///
    /// # Errors
    /// `AccessDenied`, or this node cannot answer.
    pub async fn list_directory(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        directory: Option<kiseki_common::ids::CompositionId>,
    ) -> Result<Option<crate::ops::Directory>, GatewayError> {
        let listed = self.inner.list_directory(who, namespace_id, directory);
        listed.await
    }

    /// See [`GatewayOps::list_files`].
    ///
    /// # Errors
    /// The store or the tenant's key cannot answer.
    pub async fn list_files(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Vec<crate::ops::ListedFile>, GatewayError> {
        self.inner.list_files(who, namespace_id).await
    }

    /// See [`GatewayOps::change_name`].
    ///
    /// # Errors
    /// `NotFound`, `AlreadyExists` or `ServiceUnavailable`.
    pub async fn change_name(
        &self,
        who: &Requester,
        change: kiseki_composition::node::NamedChange,
        sends: &crate::ops::Sends,
    ) -> Result<(), GatewayError> {
        self.inner.change_name(who, change, sends).await
    }

    /// See [`GatewayOps::judge_leases`].
    pub async fn judge_leases(
        &self,
        who: &Requester,
        proofs: &[kiseki_log::leases::LeaseProof],
    ) -> Result<(), GatewayError> {
        self.inner.judge_leases(who, proofs).await
    }

    /// See [`GatewayOps::outcome`].
    pub fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        self.inner.outcome(change)
    }

    /// See [`GatewayOps::write_memory`].
    pub fn write_memory(&self) -> std::sync::Arc<crate::write_memory::WriteMemory> {
        self.inner.write_memory()
    }

    /// See [`GatewayOps::create_node`].
    ///
    /// # Errors
    /// `AlreadyExists`: the name is taken.
    pub async fn create_node(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
        node: kiseki_composition::node::NodeCreate,
    ) -> Result<CompositionId, GatewayError> {
        self.inner.create_node(who, namespace_id, name, node).await
    }

    /// See [`GatewayOps::current_name`].
    ///
    /// # Errors
    /// `ServiceUnavailable`: the read floor is not met yet.
    pub async fn current_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
        surface: crate::ops::ReadSurface,
    ) -> Result<Option<String>, GatewayError> {
        self.inner
            .current_name(who, namespace_id, composition_id, surface)
            .await
    }
}
