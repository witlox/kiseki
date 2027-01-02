//! `UploadService`: what nodes ask each other about uploads in parts (GH #716, ADR-040 §D11).
//! Both ends of it.

use std::sync::Arc;

use kiseki_common::ids::{ChunkId, ChunkRef, CompositionId, NamespaceId, NodeId, OrgId};
use kiseki_common::time::HybridLogicalClock;
use kiseki_composition::rights::SealedRecord;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_proto::v1 as pb;
use pb::upload_service_client::UploadServiceClient;
use pb::upload_service_server::UploadService;
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status};

use super::proxy_client::{ProxyClient, ProxyError};
use crate::mem_gateway::uploads::{
    Completes, LookedAt, Made, NewPart, OpenUpload, UploadsElsewhere,
};
use crate::{GatewayError, InMemoryGateway};

/// Which nodes the cluster has.
#[async_trait::async_trait]
pub trait ClusterNodes: Send + Sync {
    /// Whether the cluster has the node, as far as is known here. It may be down. One that was
    /// evicted is gone with all its uploads.
    async fn has(&self, node: NodeId) -> bool;
}

/// Asks the other nodes, over the connections that appends are forwarded on.
pub struct AskUploads {
    proxy: Arc<ProxyClient>,
    nodes: Arc<dyn ClusterNodes>,
}

/// The refusal of another node as it goes to the node that asked.
fn to_status(e: GatewayError) -> Status {
    match e {
        GatewayError::NotFound(m) => Status::not_found(m),
        GatewayError::InvalidArgument(m) => Status::invalid_argument(m),
        GatewayError::AlreadyExists(m) => Status::already_exists(m),
        GatewayError::TenantShredded(m) => Status::failed_precondition(m),
        GatewayError::ServiceUnavailable(m) => Status::unavailable(m),
        // Not as INTERNAL: gRPC says that itself when a connection breaks.
        e => Status::aborted(e.to_string()),
    }
}

/// What `node` answered. Whatever it did not say itself is that it does not answer now.
fn from_status(node: NodeId, answer: &Status) -> GatewayError {
    let m = answer.message().to_owned();
    match answer.code() {
        Code::NotFound => GatewayError::NotFound(m),
        Code::InvalidArgument => GatewayError::InvalidArgument(m),
        Code::AlreadyExists => GatewayError::AlreadyExists(m),
        Code::FailedPrecondition => GatewayError::TenantShredded(m),
        Code::Aborted => GatewayError::Upstream(m),
        _ => {
            tracing::warn!(node = node.0, error = %answer, "upload in parts: its node does not answer");
            no_answer(node)
        }
    }
}

/// It may come back, and have the upload then.
fn no_answer(node: NodeId) -> GatewayError {
    GatewayError::ServiceUnavailable(format!(
        "node {}, which has this upload, does not answer now: try again, or begin another upload",
        node.0
    ))
}

fn open_to_proto(upload: &OpenUpload) -> pb::OpenUpload {
    pb::OpenUpload {
        upload_id: upload.id.clone(),
        tenant_id: Some(pb::OrgId {
            value: upload.tenant.0.to_string(),
        }),
        namespace_id: Some(pb::NamespaceId {
            value: upload.namespace.0.to_string(),
        }),
    }
}

fn invalid(what: &str) -> Status {
    Status::invalid_argument(format!("UploadService: {what}"))
}

fn open_from_proto(upload: Option<pb::OpenUpload>) -> Result<OpenUpload, Status> {
    let upload = upload.ok_or_else(|| invalid("no upload"))?;
    let id = |text: Option<String>| text.and_then(|text| uuid::Uuid::parse_str(&text).ok());
    let tenant = id(upload.tenant_id.map(|id| id.value)).ok_or_else(|| invalid("no tenant"))?;
    let namespace = id(upload.namespace_id.map(|id| id.value));
    Ok(OpenUpload {
        id: upload.upload_id,
        tenant: OrgId(tenant),
        namespace: NamespaceId(namespace.ok_or_else(|| invalid("no namespace"))?),
    })
}

fn chunk_from_proto(id: Option<pb::ChunkId>) -> Result<ChunkId, Status> {
    let bytes = id.and_then(|id| <[u8; 32]>::try_from(id.value).ok());
    bytes.map(ChunkId).ok_or_else(|| invalid("no chunk id"))
}

fn seq_to_proto(seq: PerspectiveSeq) -> pb::HybridLogicalClock {
    pb::HybridLogicalClock {
        physical_ms: seq.0.physical_ms,
        logical: seq.0.logical,
        node_id: seq.0.node_id.0,
    }
}

fn seq_from_proto(seq: Option<pb::HybridLogicalClock>) -> Option<PerspectiveSeq> {
    let of = |seq: pb::HybridLogicalClock| HybridLogicalClock {
        physical_ms: seq.physical_ms,
        logical: seq.logical,
        node_id: NodeId(seq.node_id),
    };
    seq.map(of).map(PerspectiveSeq)
}

fn record_to_bytes(record: &SealedRecord) -> Result<Vec<u8>, GatewayError> {
    postcard::to_allocvec(record).map_err(|e| GatewayError::Upstream(e.to_string()))
}

fn record_from_bytes(bytes: &[u8]) -> Option<SealedRecord> {
    match postcard::take_from_bytes(bytes) {
        Ok((record, [])) => Some(record),
        _ => None,
    }
}

impl AskUploads {
    /// To ask the nodes that `proxy` has the addresses of.
    #[must_use]
    pub fn new(proxy: Arc<ProxyClient>, nodes: Arc<dyn ClusterNodes>) -> Self {
        Self { proxy, nodes }
    }

    async fn client(&self, node: NodeId) -> Result<UploadServiceClient<Channel>, GatewayError> {
        if !self.nodes.has(node).await {
            let why = format!(
                "the cluster has no node {} that could have this upload",
                node.0
            );
            return Err(GatewayError::NotFound(why));
        }
        let channel = self.proxy.acquire_channel(node).await;
        let channel = channel.map_err(|e: ProxyError| {
            tracing::warn!(node = node.0, error = %e, "upload in parts: its node cannot be reached");
            no_answer(node)
        })?;
        Ok(UploadServiceClient::new(channel))
    }
}

#[async_trait::async_trait]
impl UploadsElsewhere for AskUploads {
    async fn look(
        &self,
        node: NodeId,
        upload: &OpenUpload,
        part_number: u32,
    ) -> Result<LookedAt, GatewayError> {
        let ask = pb::LookAtUploadRequest {
            upload: Some(open_to_proto(upload)),
            part_number,
        };
        let told = self.client(node).await?.look_at_upload(ask).await;
        let told = told.map_err(|e| from_status(node, &e))?.into_inner();
        let about = record_from_bytes(&told.about);
        let about = about.ok_or_else(|| GatewayError::Upstream("an unreadable answer".into()))?;
        Ok(LookedAt {
            about,
            part_length: told.part_length,
        })
    }

    async fn add_part(
        &self,
        node: NodeId,
        upload: &OpenUpload,
        part: NewPart,
    ) -> Result<(), GatewayError> {
        let ask = pb::AddPartRequest {
            upload: Some(open_to_proto(upload)),
            part_number: part.number,
            chunk_id: Some(pb::ChunkId {
                value: part.chunk.chunk_id.0.to_vec(),
            }),
            wrapped_secret: part.chunk.wrapped_secret,
            length: part.length,
        };
        let told = self.client(node).await?.add_part(ask).await;
        told.map(|_| ()).map_err(|e| from_status(node, &e))
    }

    async fn complete(
        &self,
        node: NodeId,
        upload: &OpenUpload,
        how: Completes,
    ) -> Result<Option<Made>, GatewayError> {
        let (listed, rights) = (how.listed, how.rights);
        let rights = rights.as_ref().map(record_to_bytes).transpose()?;
        let part = |(part_number, chunk): (u32, ChunkId)| pb::UploadedPart {
            part_number,
            chunk_id: Some(pb::ChunkId {
                value: chunk.0.to_vec(),
            }),
        };
        let ask = pb::CompleteUploadRequest {
            upload: Some(open_to_proto(upload)),
            every_part: listed.is_none(),
            parts: listed.into_iter().flatten().map(part).collect(),
            rights: rights.unwrap_or_default(),
            after: Some(seq_to_proto(how.after)),
        };
        let told = self.client(node).await?.complete_upload(ask).await;
        let told = told.map_err(|e| from_status(node, &e))?.into_inner();
        let Some(object) = told.object else {
            return Ok(None);
        };
        let unreadable = || GatewayError::Upstream("an unreadable answer".into());
        let object = uuid::Uuid::parse_str(&object.value).map_err(|_| unreadable())?;
        Ok(Some(Made {
            object: CompositionId(object),
            upto: seq_from_proto(told.upto).ok_or_else(unreadable)?,
        }))
    }

    async fn abort(&self, node: NodeId, upload: &OpenUpload) -> Result<(), GatewayError> {
        let ask = pb::AbortUploadRequest {
            upload: Some(open_to_proto(upload)),
        };
        let told = self.client(node).await?.abort_upload(ask).await;
        told.map(|_| ()).map_err(|e| from_status(node, &e))
    }
}

/// Answers other nodes from what this one has. Whoever mounts it lets only nodes in.
pub struct AnswerUploads {
    gateway: Arc<InMemoryGateway>,
}

impl AnswerUploads {
    /// For the uploads of `gateway`.
    #[must_use]
    pub fn new(gateway: Arc<InMemoryGateway>) -> Self {
        Self { gateway }
    }
}

#[tonic::async_trait]
impl UploadService for AnswerUploads {
    async fn look_at_upload(
        &self,
        req: Request<pb::LookAtUploadRequest>,
    ) -> Result<Response<pb::LookAtUploadResponse>, Status> {
        let req = req.into_inner();
        let upload = open_from_proto(req.upload)?;
        let looked = self.gateway.look_at_upload(&upload, req.part_number).await;
        let looked = looked.map_err(to_status)?;
        Ok(Response::new(pb::LookAtUploadResponse {
            about: record_to_bytes(&looked.about).map_err(to_status)?,
            part_length: looked.part_length,
        }))
    }

    async fn add_part(
        &self,
        req: Request<pb::AddPartRequest>,
    ) -> Result<Response<pb::AddPartResponse>, Status> {
        let req = req.into_inner();
        let upload = open_from_proto(req.upload)?;
        let part = NewPart {
            number: req.part_number,
            chunk: ChunkRef::new(chunk_from_proto(req.chunk_id)?, req.wrapped_secret),
            length: req.length,
        };
        self.gateway.add_part(&upload, part).map_err(to_status)?;
        Ok(Response::new(pb::AddPartResponse {}))
    }

    async fn complete_upload(
        &self,
        req: Request<pb::CompleteUploadRequest>,
    ) -> Result<Response<pb::CompleteUploadResponse>, Status> {
        let req = req.into_inner();
        let upload = open_from_proto(req.upload)?;
        if req.every_part != req.parts.is_empty() {
            return Err(invalid("a list of parts, or every part"));
        }
        let part =
            |part: pb::UploadedPart| Ok((part.part_number, chunk_from_proto(part.chunk_id)?));
        let listed: Result<Vec<_>, Status> = req.parts.into_iter().map(part).collect();
        let listed = (!req.every_part).then_some(listed?);
        let rights = if req.rights.is_empty() {
            None
        } else {
            let rights = record_from_bytes(&req.rights);
            Some(rights.ok_or_else(|| invalid("unreadable rights"))?)
        };
        // Large: on the heap.
        let how = Completes {
            listed,
            rights,
            after: seq_from_proto(req.after).ok_or_else(|| invalid("no sequence"))?,
        };
        let made = Box::pin(self.gateway.complete_for(&upload, how));
        let made = made.await.map_err(to_status)?;
        Ok(Response::new(pb::CompleteUploadResponse {
            object: made.map(|made| pb::CompositionId {
                value: made.object.0.to_string(),
            }),
            upto: made.map(|made| seq_to_proto(made.upto)),
        }))
    }

    async fn abort_upload(
        &self,
        req: Request<pb::AbortUploadRequest>,
    ) -> Result<Response<pb::AbortUploadResponse>, Status> {
        let upload = open_from_proto(req.into_inner().upload)?;
        self.gateway.abort_for(&upload).await.map_err(to_status)?;
        Ok(Response::new(pb::AbortUploadResponse {}))
    }
}
