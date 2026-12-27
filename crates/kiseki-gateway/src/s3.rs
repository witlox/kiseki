//! S3 gateway (ADR-014).
//!
//! S3 API subset translating object operations to `GatewayOps`.
//! Full implementation requires S3 signature verification and HTTP routing;
//! this provides the domain-level `GetObject`/`PutObject` path.

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::rights::{Policy, Requester};

use crate::error::GatewayError;
use crate::mem_gateway::rights::AskedPolicy;
use crate::ops::{
    GatewayOps, ListedObject, ListedPart, ObjectAttributes, ReadRequest, Upload, WriteRequest,
};

/// S3 `GetObject` request.
#[derive(Clone, Debug)]
pub struct GetObjectRequest {
    /// Who asks.
    pub who: Requester,
    /// Namespace (S3 bucket).
    pub namespace_id: NamespaceId,
    /// Object key (mapped to composition ID).
    pub composition_id: CompositionId,
}

/// S3 `GetObject` response.
#[derive(Clone, Debug)]
pub struct GetObjectResponse {
    /// Object body (plaintext).
    pub body: Vec<u8>,
    /// Content length.
    pub content_length: u64,
    /// Content-Type carried through from PUT (RFC 6838).
    pub content_type: Option<String>,
    /// When it was written, in milliseconds since 1970.
    pub written_ms: Option<u64>,
}

/// S3 `PutObject` request.
#[derive(Clone, Debug)]
pub struct PutObjectRequest {
    /// Who asks.
    pub who: Requester,
    /// Namespace (S3 bucket).
    pub namespace_id: NamespaceId,
    /// Object body (plaintext).
    pub body: Vec<u8>,
    /// Content-Type to attach for round-trip on GET (RFC 6838).
    pub content_type: Option<String>,
    /// User-supplied object key (URL path component). The S3 PUT
    /// path passes this through to the gateway's `name` field so the
    /// composition is bound in the namespace's secondary index. When
    /// `None`, the object is unnamed (UUID-only) — useful for tests
    /// or programmatic callers that address by `composition_id` only.
    pub key: Option<String>,
    /// Optional HTTP-derived conditional check applied against the
    /// existing key binding. `IfNoneMatch` corresponds to the S3
    /// `x-amz-` and HTTP `If-None-Match: *` semantics; `IfMatch`
    /// corresponds to `If-Match: <etag>`.
    pub conditional: Option<crate::ops::WriteConditional>,
    /// Optional workflow correlation token — the S3 layer parses
    /// `x-kiseki-workflow-ref: <uuid>` from the PUT headers and
    /// passes the 16-byte handle through. The gateway validates it
    /// against its shared `WorkflowTable` and emits per-result
    /// counter ticks; the request itself proceeds either way (I-WA1).
    pub workflow_ref: Option<[u8; 16]>,
}

/// S3 `PutObject` response.
#[derive(Clone, Debug)]
pub struct PutObjectResponse {
    /// `ETag` (composition ID).
    pub etag: String,
}

/// S3 gateway — translates S3 operations to `GatewayOps`.
pub struct S3Gateway<G: GatewayOps> {
    inner: G,
}

impl<G: GatewayOps> S3Gateway<G> {
    /// Create a new S3 gateway wrapping a `GatewayOps` implementation.
    #[must_use]
    pub fn new(inner: G) -> Self {
        Self { inner }
    }

    /// [`GatewayOps::presented_read_floor`].
    ///
    /// # Errors
    /// See there.
    pub async fn presented_read_floor(
        &self,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        self.inner.presented_read_floor(namespace_id).await
    }

    /// [`GatewayOps::perspective_now`].
    pub fn perspective_now(&self) -> Option<kiseki_log::intent::PerspectiveSeq> {
        self.inner.perspective_now()
    }

    /// [`GatewayOps::observe_perspective`].
    ///
    /// # Errors
    /// See there.
    pub fn observe_perspective(
        &self,
        seq: kiseki_log::intent::PerspectiveSeq,
    ) -> Result<(), GatewayError> {
        self.inner.observe_perspective(seq)
    }

    /// S3 `GetObject` — reads an object and returns the plaintext body
    /// plus stored Content-Type (RFC 6838 round-trip).
    pub async fn get_object(
        &self,
        req: GetObjectRequest,
    ) -> Result<GetObjectResponse, GatewayError> {
        let read_resp = self
            .inner
            .read(ReadRequest {
                who: req.who.clone(),
                namespace_id: req.namespace_id,
                composition_id: req.composition_id,
                offset: 0,
                length: u64::MAX,
                surface: crate::ops::ReadSurface::Object,
            })
            .await?;

        Ok(GetObjectResponse {
            content_length: read_resp.data.len() as u64,
            content_type: read_resp.content_type,
            written_ms: read_resp.written_ms,
            body: read_resp.data,
        })
    }

    /// S3 `PutObject` — writes an object, returns the `ETag`. The
    /// optional Content-Type is attached to the resulting composition
    /// so a subsequent GET on any gateway instance round-trips it
    /// (RFC 6838 / ADV-PA-4).
    ///
    /// Uses [`GatewayOps::write_with_forwarding`] (ADR-042 §4 / ADR-014)
    /// so a `LogError::ForwardToLeader` from a follower openraft store
    /// surfaces as `GatewayError::ForwardToLeader { leader_node_id }`
    /// instead of being collapsed onto `Upstream`. The S3 HTTP handler
    /// (`s3_server::put_or_upload_part`) consumes that variant to emit
    /// a 307 Temporary Redirect at the leader (`Location:` header).
    /// Backends without per-shard Raft (in-process / single-node test
    /// gateways) inherit the default `write_with_forwarding` impl that
    /// delegates to `write` — zero behavior change for those.
    pub async fn put_object(
        &self,
        req: PutObjectRequest,
    ) -> Result<PutObjectResponse, GatewayError> {
        let write_resp = self
            .inner
            .write_with_forwarding(WriteRequest {
                who: req.who.clone(),
                namespace_id: req.namespace_id,
                data: req.body,
                name: req.key,
                conditional: req.conditional,
                workflow_ref: req.workflow_ref,
                // S3 path: no native-protocol idempotency_key; S3
                // clients dedup via PutObject's natural overwrite +
                // ETag semantics, not the per-tenant dedup table.
                idempotency_key: None,
                comp_id_override: None,
                // S3 x-amz-storage-class → tier mapping is a thin
                // per-protocol adapter (ADR-045 §D5); not yet wired.
                tier: None,
                // ADR-047: S3 PutObject is async-ack-eligible (object
                // semantics, bounded-stale per ADR-014).
                surface: crate::ops::WriteSurface::S3,
                continues: None,
                content_type: req.content_type,
            })
            .await?;

        Ok(PutObjectResponse {
            etag: write_resp.composition_id.0.to_string(),
        })
    }

    /// The objects of a bucket by their keys. One without a key, such as the
    /// content that an overwrite replaced, is not among them.
    pub async fn list_objects(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        prefix: Option<&str>,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        self.inner.list_named(who, namespace_id, prefix).await
    }

    /// Resolve a URL key to a `composition_id` via the per-bucket name
    /// index. Returns `None` when no composition is bound to the key.
    pub async fn lookup_object_by_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<Option<CompositionId>, GatewayError> {
        self.inner
            .lookup_object_by_name(who, namespace_id, name)
            .await
    }

    /// Delete an object by URL key (S3 DELETE-by-key). Resolves the
    /// name to a `composition_id` then routes through the standard
    /// delete path so chunk refcounts and the Raft Delete delta are
    /// emitted normally.
    pub async fn delete_by_name(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<bool, GatewayError> {
        self.inner.delete_by_name(who, namespace_id, name).await
    }

    /// See [`GatewayOps::make_namespace`].
    pub async fn make_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        self.inner.make_namespace(who, namespace_id, name).await
    }

    /// See [`GatewayOps::see_namespace`].
    pub async fn see_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        self.inner.see_namespace(who, namespace_id).await
    }

    /// See [`GatewayOps::namespace_names`].
    pub async fn namespace_names(&self, who: &Requester) -> Result<Vec<String>, GatewayError> {
        self.inner.namespace_names(who).await
    }

    /// See [`GatewayOps::remove_namespace`].
    pub async fn remove_namespace(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        self.inner.remove_namespace(who, namespace_id).await
    }

    /// See [`GatewayOps::namespace_policy`].
    pub async fn namespace_policy(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
    ) -> Result<Option<Policy>, GatewayError> {
        self.inner.namespace_policy(who, namespace_id).await
    }

    /// See [`GatewayOps::change_namespace_policy`].
    pub async fn change_namespace_policy(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<String, GatewayError> {
        let inner = &self.inner;
        inner
            .change_namespace_policy(who, namespace_id, policy)
            .await
    }

    /// See [`GatewayOps::attributes`].
    ///
    /// # Errors
    /// See there.
    pub async fn attributes(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<ObjectAttributes, GatewayError> {
        self.inner
            .attributes(who, namespace_id, composition_id)
            .await
    }
}

/// S3 `CreateMultipartUpload` request.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct CreateMultipartUploadRequest {
    /// Who asks.
    pub who: Requester,
    pub namespace_id: NamespaceId,
    pub key: String,
}

/// S3 `CreateMultipartUpload` response.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct CreateMultipartUploadResponse {
    pub upload_id: String,
}

/// S3 `UploadPart` request.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct UploadPartRequest {
    /// Who asks.
    pub who: Requester,
    pub namespace_id: NamespaceId,
    pub key: String,
    pub upload_id: String,
    pub part_number: u32,
    pub body: Vec<u8>,
}

/// S3 `UploadPart` response.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct UploadPartResponse {
    pub etag: String,
}

/// S3 `CompleteMultipartUpload` request.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct CompleteMultipartUploadRequest {
    /// Who asks.
    pub who: Requester,
    pub namespace_id: NamespaceId,
    pub upload_id: String,
    /// URL key the multipart upload was issued against. When `Some`,
    /// the gateway binds the resulting composition to this name in
    /// the per-bucket index so subsequent GET / DELETE / LIST by
    /// key resolve cleanly. Without this, multipart-uploaded
    /// objects would only be addressable by their UUID — a
    /// regression of the per-key naming work for plain PUT.
    pub key: Option<String>,
    /// The parts that make the object. `None`: all that were uploaded.
    pub parts: Option<Vec<ListedPart>>,
}

/// S3 `CompleteMultipartUpload` response.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct CompleteMultipartUploadResponse {
    pub etag: String,
}

/// S3 `AbortMultipartUpload` request.
#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct AbortMultipartUploadRequest {
    /// Who asks.
    pub who: Requester,
    pub namespace_id: NamespaceId,
    pub key: String,
    pub upload_id: String,
}

impl<G: GatewayOps> S3Gateway<G> {
    /// S3 `CreateMultipartUpload`.
    pub async fn create_multipart_upload(
        &self,
        req: &CreateMultipartUploadRequest,
    ) -> Result<CreateMultipartUploadResponse, GatewayError> {
        let upload = self
            .inner
            .start_multipart(&req.who, req.namespace_id, &req.key)
            .await?;
        Ok(CreateMultipartUploadResponse {
            upload_id: upload.id,
        })
    }

    /// S3 `UploadPart`.
    pub async fn upload_part(
        &self,
        req: &UploadPartRequest,
    ) -> Result<UploadPartResponse, GatewayError> {
        let upload = Upload {
            who: req.who.clone(),
            namespace_id: req.namespace_id,
            id: req.upload_id.clone(),
            name: Some(req.key.clone()),
        };
        let etag = self
            .inner
            .upload_part(&upload, req.part_number, &req.body)
            .await?;
        Ok(UploadPartResponse { etag })
    }

    /// S3 `CompleteMultipartUpload`. When the request carries a
    /// `key`, the resulting composition is bound to it in the
    /// gateway's name index so subsequent GET-by-key / DELETE-by-key
    /// / LIST behave the same as for plain PUT — and the binding is
    /// emitted via the Raft Create-delta so followers replay it
    /// (multi-node correctness, vs. the prior local-only bind).
    pub async fn complete_multipart_upload(
        &self,
        req: &CompleteMultipartUploadRequest,
    ) -> Result<CompleteMultipartUploadResponse, GatewayError> {
        let upload = Upload {
            who: req.who.clone(),
            namespace_id: req.namespace_id,
            id: req.upload_id.clone(),
            name: req.key.clone(),
        };
        let comp_id = self
            .inner
            .complete_parts(&upload, req.key.as_deref(), req.parts.as_deref())
            .await?;
        Ok(CompleteMultipartUploadResponse {
            etag: comp_id.0.to_string(),
        })
    }

    /// S3 `AbortMultipartUpload`.
    pub async fn abort_multipart_upload(
        &self,
        req: &AbortMultipartUploadRequest,
    ) -> Result<(), GatewayError> {
        let upload = Upload {
            who: req.who.clone(),
            namespace_id: req.namespace_id,
            id: req.upload_id.clone(),
            name: Some(req.key.clone()),
        };
        self.inner.abort_multipart(&upload).await
    }
}
