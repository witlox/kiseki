//! Remote HTTP gateway — bridges `kiseki-client mount` (FUSE) to a
//! running kiseki-server cluster.
//!
//! The FUSE binary historically wired an in-process `InMemoryGateway`,
//! which means a `kiseki-client mount` was a self-contained sandbox —
//! reads/writes never touched the cluster, and the `--endpoint` flag
//! was decorative. Phase 15c.6 closes the gap with a network-attached
//! `GatewayOps` impl over the cluster's S3 listener (port 9000).
//!
//! Why HTTP-over-S3 and not gRPC?
//!
//!   * The cluster already exposes the data plane via HTTP/S3 (port
//!     9000) — same code path as `aws s3 cp`. No new gRPC service or
//!     proto definitions to design.
//!   * S3 keys ARE composition UUIDs (kiseki returns the etag = the
//!     `composition_id` from PUT). Read by `composition_id` maps directly
//!     to GET `/<namespace>/<uuid>`.
//!   * mTLS upgrade is one rustls config away when the cluster moves
//!     off the audited plaintext fallback (ADR-038 §D4.2).
//!
//! Limitations (deliberate — surfaced rather than hidden):
//!
//!   * Multipart upload methods (`start_multipart`, `upload_part`,
//!     `complete_multipart`, `abort_multipart`) are wired to the S3
//!     server's multipart endpoints.
//!   * An object is read and deleted by its key, which only the client
//!     that stored it knows here (`GatewayOps` speaks of ids).
//!   * No POSIX verbs: a FUSE mount over the S3 listener is refused
//!     (`fuse_fs::fuse_endpoint_refusal`, I-V3).
//!   * Encryption keys live SERVER-SIDE: the gateway encrypts with
//!     the namespace's key before chunk store writes, so the
//!     client sends plaintext. If the deployment requires E2EE the
//!     client must encrypt before PUT — explicit Phase 16 deferral.

#![cfg(feature = "remote-http")]

use std::collections::HashMap;
use std::sync::Mutex;

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::ops::{
    GatewayOps, ListedPart, ReadRequest, ReadResponse, Upload, WriteRequest, WriteResponse,
};

/// Network-attached `GatewayOps` impl. Talks to a kiseki-server's S3
/// listener over plaintext HTTP today; pluggable to HTTPS via the
/// rustls feature on `reqwest` when the cluster is mTLS-only.
pub struct RemoteHttpGateway {
    base_url: String,
    client: reqwest::Client,
    /// The keys of the objects that it stored: S3 knows no ids.
    keys: Mutex<HashMap<CompositionId, String>>,
    /// Those of the uploads that it started.
    uploads: Mutex<HashMap<String, String>>,
}

impl RemoteHttpGateway {
    /// Create a gateway pointing at `http://<host>:<port>` (no
    /// trailing slash). The first segment of every request path is
    /// the namespace name (`default` for the bootstrap namespace).
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let trimmed = base_url.trim_end_matches('/').to_owned();
        let client = reqwest::Client::builder()
            .build()
            .expect("reqwest::Client::builder cannot fail with default config");
        Self {
            base_url: trimmed,
            client,
            keys: Mutex::default(),
            uploads: Mutex::default(),
        }
    }

    /// The URL of an object that this client stored.
    fn url_of(&self, ns: &str, id: CompositionId) -> Result<String, GatewayError> {
        let keys = self.keys.lock().map_err(|e| lock_error(&e))?;
        let key = keys.get(&id);
        let key = key.ok_or_else(|| {
            GatewayError::NotFound("this client did not store such an object".into())
        })?;
        Ok(format!("{}/{ns}/{key}", self.base_url))
    }

    /// The key that an upload was started with.
    fn upload_key(&self, upload: &Upload) -> Result<String, GatewayError> {
        let uploads = self.uploads.lock().map_err(|e| lock_error(&e))?;
        let key = uploads.get(&upload.id).cloned();
        key.ok_or_else(|| GatewayError::NotFound(format!("multipart upload {}", upload.id)))
    }

    fn ns_to_path(namespace_id: NamespaceId) -> &'static str {
        // Kiseki's S3 listener exports a single namespace named
        // `default` for the bootstrap tenant. Until per-namespace
        // S3 path mapping lands (Phase 15c.7), every remote-http
        // mount targets `default`.
        let _ = namespace_id;
        "default"
    }

    /// Map a `reqwest::Error` to `GatewayError`. Network errors are
    /// `ProtocolError`; HTTP status codes are recognized as the
    /// closest semantic equivalent.
    fn map_error(e: &reqwest::Error) -> GatewayError {
        GatewayError::ProtocolError(format!("remote http: {e}"))
    }
}

fn lock_error(e: &dyn std::fmt::Display) -> GatewayError {
    GatewayError::ProtocolError(format!("lock: {e}"))
}

/// The body of a `CompleteMultipartUpload`. An `ETag` is what the server
/// answered for the part: hex digits.
fn part_list(parts: &[ListedPart]) -> String {
    let part = |p: &ListedPart| {
        let (number, etag) = (p.number, &p.etag);
        format!("<Part><PartNumber>{number}</PartNumber><ETag>&quot;{etag}&quot;</ETag></Part>")
    };
    let parts: String = parts.iter().map(part).collect();
    format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>")
}

#[async_trait::async_trait]
impl GatewayOps for RemoteHttpGateway {
    #[tracing::instrument(level = "debug", skip(self, req), fields(namespace = ?req.namespace_id, composition = %req.composition_id.0))]
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        let ns = Self::ns_to_path(req.namespace_id);
        let url = self.url_of(ns, req.composition_id)?;

        // Use HTTP Range to fetch [offset, offset+length).
        // Kiseki's S3 server honors RFC 9110 §14.2 byte-range
        // requests; the response is `206 Partial Content` with the
        // requested slice + `Content-Range` for verification.
        let end = req.offset.saturating_add(req.length).saturating_sub(1);
        let range = format!("bytes={}-{}", req.offset, end);

        let resp = self
            .client
            .get(&url)
            .header("Range", &range)
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(GatewayError::ProtocolError("composition not found".into()));
        }
        if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(GatewayError::ProtocolError(format!(
                "remote read returned HTTP {status}"
            )));
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        // EOF inference: when the server returned the full remaining
        // tail (or 200 OK with a body shorter than requested), mark
        // EOF. The kernel's stat-based EOF check covers most paths
        // but FUSE callers also trust the gateway's eof flag.
        let bytes = resp.bytes().await.map_err(|e| Self::map_error(&e))?;
        let eof = bytes.len() < usize::try_from(req.length).unwrap_or(usize::MAX);

        Ok(ReadResponse {
            data: bytes.to_vec(),
            eof,
            content_type,
            written_ms: None,
        })
    }

    #[tracing::instrument(level = "debug", skip(self, req), fields(namespace = ?req.namespace_id, bytes = req.data.len()))]
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        let ns = Self::ns_to_path(req.namespace_id);

        // The server answers the object's id as the ETag.
        let key = uuid::Uuid::new_v4().to_string();
        let url = format!("{}/{}/{}", self.base_url, ns, key);

        let mut put = self.client.put(&url);
        if let Some(content_type) = &req.content_type {
            put = put.header("content-type", content_type);
        }
        let resp = put
            .body(req.data.clone())
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(GatewayError::ProtocolError(format!(
                "remote write returned HTTP {status}"
            )));
        }

        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_owned())
            .ok_or_else(|| GatewayError::ProtocolError("PUT response missing etag".into()))?;

        let composition_id = uuid::Uuid::parse_str(&etag)
            .map(CompositionId)
            .map_err(|_| GatewayError::ProtocolError(format!("etag is not a UUID: {etag}")))?;
        let mut keys = self.keys.lock().map_err(|e| lock_error(&e))?;
        keys.insert(composition_id, key);

        Ok(WriteResponse {
            composition_id,
            bytes_written: req.data.len() as u64,
        })
    }

    async fn list(
        &self,
        who: &kiseki_common::rights::Requester,
        namespace_id: NamespaceId,
    ) -> Result<Vec<(CompositionId, u64)>, GatewayError> {
        let tenant_id = who.tenant();
        // An empty list would say that there is nothing.
        let _ = (tenant_id, namespace_id);
        Err(GatewayError::OperationNotSupported(
            "LIST over the S3 listener".into(),
        ))
    }

    async fn delete(
        &self,
        _who: &kiseki_common::rights::Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<(), GatewayError> {
        let ns = Self::ns_to_path(namespace_id);
        let url = self.url_of(ns, composition_id)?;
        let resp = self
            .client
            .delete(&url)
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(GatewayError::ProtocolError(format!(
                "remote delete returned HTTP {}",
                resp.status()
            )));
        }
        Ok(())
    }

    async fn start_multipart(
        &self,
        who: &kiseki_common::rights::Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<Upload, GatewayError> {
        let ns = Self::ns_to_path(namespace_id);
        // As in `write`.
        let key = uuid::Uuid::new_v4().to_string();
        let url = format!("{}/{}/{}?uploads=", self.base_url, ns, key);
        let resp = self
            .client
            .post(&url)
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;
        if !resp.status().is_success() {
            return Err(GatewayError::ProtocolError(format!(
                "remote start_multipart returned HTTP {}",
                resp.status()
            )));
        }
        let body = resp.text().await.map_err(|e| Self::map_error(&e))?;
        // The server makes the id: a UUID, so nothing in it is escaped.
        let id = body.split_once("<UploadId>").and_then(|(_, rest)| {
            let (id, _) = rest.split_once("</UploadId>")?;
            Some(Upload {
                who: who.clone(),
                namespace_id,
                id: id.to_owned(),
                name: Some(name.to_owned()),
            })
        });
        let upload = id.ok_or_else(|| {
            GatewayError::ProtocolError("start_multipart: missing UploadId".into())
        })?;
        let mut uploads = self.uploads.lock().map_err(|e| lock_error(&e))?;
        uploads.insert(upload.id.clone(), key);
        Ok(upload)
    }

    async fn upload_part(
        &self,
        upload: &Upload,
        part_number: u32,
        data: &[u8],
    ) -> Result<String, GatewayError> {
        // PUT /{bucket}/{key}?uploadId=X&partNumber=N
        let ns = Self::ns_to_path(upload.namespace_id);
        let key = self.upload_key(upload)?;
        let url = format!(
            "{}/{}/{}?uploadId={}&partNumber={}",
            self.base_url, ns, key, upload.id, part_number
        );
        let resp = self
            .client
            .put(&url)
            .body(data.to_vec())
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;
        if !resp.status().is_success() {
            return Err(GatewayError::ProtocolError(format!(
                "remote upload_part returned HTTP {}",
                resp.status()
            )));
        }
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_owned())
            .ok_or_else(|| {
                GatewayError::ProtocolError("upload_part response missing etag".into())
            })?;
        Ok(etag)
    }

    async fn complete_parts(
        &self,
        upload: &Upload,
        _name: Option<&str>,
        parts: Option<&[ListedPart]>,
    ) -> Result<CompositionId, GatewayError> {
        // POST /{bucket}/{key}?uploadId=X
        let ns = Self::ns_to_path(upload.namespace_id);
        let key = self.upload_key(upload)?;
        let url = format!("{}/{}/{}?uploadId={}", self.base_url, ns, key, upload.id);
        let resp = self
            .client
            .post(&url)
            .body(parts.map(part_list).unwrap_or_default())
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;
        if !resp.status().is_success() {
            return Err(GatewayError::ProtocolError(format!(
                "remote complete_multipart returned HTTP {}",
                resp.status()
            )));
        }
        let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok());
        let etag = etag.map(|v| v.trim_matches('"')).ok_or_else(|| {
            GatewayError::ProtocolError("complete_multipart: missing etag".into())
        })?;
        let id = uuid::Uuid::parse_str(etag).map_err(|_| {
            GatewayError::ProtocolError(format!("complete_multipart: etag is not a UUID: {etag}"))
        })?;
        let mut uploads = self.uploads.lock().map_err(|e| lock_error(&e))?;
        uploads.remove(&upload.id);
        let mut keys = self.keys.lock().map_err(|e| lock_error(&e))?;
        keys.insert(CompositionId(id), key);
        Ok(CompositionId(id))
    }

    async fn abort_multipart(&self, upload: &Upload) -> Result<(), GatewayError> {
        // DELETE /{bucket}/{key}?uploadId=X
        let ns = Self::ns_to_path(upload.namespace_id);
        let key = self.upload_key(upload)?;
        let url = format!("{}/{}/{}?uploadId={}", self.base_url, ns, key, upload.id);
        let resp = self
            .client
            .delete(&url)
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(GatewayError::ProtocolError(format!(
                "remote abort_multipart returned HTTP {}",
                resp.status()
            )));
        }
        Ok(())
    }

    async fn ensure_namespace(
        &self,
        _who: &kiseki_common::rights::Requester,
        namespace_id: NamespaceId,
    ) -> Result<(), GatewayError> {
        // PUT /{bucket} — CreateBucket
        let ns = Self::ns_to_path(namespace_id);
        let url = format!("{}/{}", self.base_url, ns);
        let resp = self
            .client
            .put(&url)
            .send()
            .await
            .map_err(|e| Self::map_error(&e))?;
        // 200 = created, 409 = already exists — both are success.
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::CONFLICT {
            return Err(GatewayError::ProtocolError(format!(
                "remote ensure_namespace returned HTTP {}",
                resp.status()
            )));
        }
        Ok(())
    }
}
