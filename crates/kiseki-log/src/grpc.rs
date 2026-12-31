//! gRPC service implementation for the Log context.
//!
//! Wraps a `dyn LogOps` behind the tonic-generated `LogService` trait.
//! Maps domain errors to `tonic::Status`.

use kiseki_common::ids::{ChunkId, OrgId, SequenceNumber, ShardId};
use kiseki_proto::v1::log_service_server::LogService;
use kiseki_proto::v1::{
    AppendChunkAndDeltaRequest as ProtoChunkAppendReq, AppendDeltaRequest as ProtoAppendReq,
    AppendDeltaResponse, DecrementChunkRefcountRequest, DecrementChunkRefcountResponse,
    ReadDeltasRequest as ProtoReadReq, ReadDeltasResponse, SetMaintenanceRequest,
    SetMaintenanceResponse, ShardHealthRequest, ShardHealthResponse,
};
use tonic::{Request, Response, Status};

use crate::error::LogError;
use crate::leases::{LeaseProof, LeasedFile, TakenBefore};
use crate::traits::LogOps;
use crate::traits::Placed;

/// gRPC handler wrapping a `LogOps` implementation.
pub struct LogGrpc {
    ops: std::sync::Arc<dyn LogOps + Send + Sync>,
    maintenance_recorder: Option<std::sync::Arc<dyn MaintenanceRecorder>>,
}

/// A maintenance change that has not run yet.
pub type MaintenanceChange = futures::future::BoxFuture<'static, Result<(), Status>>;

/// I-A7: records shard maintenance changes. Injected, because this crate
/// may not depend on the audit log.
#[tonic::async_trait]
pub trait MaintenanceRecorder: Send + Sync {
    /// Commit a record that `peer_cert`'s holder asked for this, run
    /// `change`, and record how it ended.
    ///
    /// # Errors
    /// `UNAVAILABLE`, with `change` never run, if the first record cannot
    /// be committed; otherwise `change`'s own error.
    async fn recorded(
        &self,
        peer_cert: Option<Vec<u8>>,
        shard: kiseki_common::ids::ShardId,
        tenant: kiseki_common::ids::OrgId,
        enabled: bool,
        change: MaintenanceChange,
    ) -> Result<(), Status>;
}

impl LogGrpc {
    /// Create a new gRPC handler.
    #[must_use]
    pub fn new(ops: std::sync::Arc<dyn LogOps + Send + Sync>) -> Self {
        Self {
            ops,
            maintenance_recorder: None,
        }
    }

    /// Record maintenance changes through `recorder`. Without one,
    /// `SetMaintenance` is refused (ADR-057 §3).
    #[must_use]
    pub fn with_maintenance_recorder(
        mut self,
        recorder: std::sync::Arc<dyn MaintenanceRecorder>,
    ) -> Self {
        self.maintenance_recorder = Some(recorder);
        self
    }
}

/// How a refusal of the log goes over the wire.
#[must_use]
pub fn to_status(e: &LogError) -> Status {
    match e {
        LogError::ShardNotFound(_) => Status::not_found(e.to_string()),
        // DeltaLogPruned (P3a) — full-replay lifecycle op refused on a
        // pruned delta log. Not retriable: history doesn't come back.
        // ShardRangeIndivisible — a split was requested on a shard whose
        // range has no interior point. Not retriable: ranges don't widen.
        // TenantShredded — crypto-shredded: gone for good, not a retry.
        LogError::MaintenanceMode(_)
        | LogError::DeltaLogPruned { .. }
        | LogError::ShardRangeIndivisible(_)
        | LogError::LeaseFenced { .. }
        | LogError::CountsElsewhere(_)
        | LogError::TenantShredded(_) => Status::failed_precondition(e.to_string()),
        LogError::ShardSplitting(_)
        | LogError::LeaderUnavailable(_)
        | LogError::ForwardToLeader { .. }
        | LogError::QuorumLost(_)
        | LogError::ShardBusy { .. }
        | LogError::Unavailable
        | LogError::TenantKeyUnavailable(_) => Status::unavailable(e.to_string()),
        LogError::KeyOutOfRange(_) => Status::out_of_range(e.to_string()),
        LogError::InvalidRange(_) => Status::invalid_argument(e.to_string()),
        // ADR-026 — StoreConstruction is a boot-fatal error (fjall
        // unopenable, openraft init failed). Surface as `internal` so
        // clients see a clear server-side failure, not a transient
        // `unavailable` they'd otherwise retry against forever.
        LogError::StoreConstruction(_) | LogError::Io(_) => Status::internal(e.to_string()),
    }
}

#[allow(clippy::result_large_err)]
fn proto_op_to_domain(op: i32) -> Result<crate::delta::OperationType, Status> {
    proto_op_to_domain_str(op).map_err(Status::invalid_argument)
}

/// Convert a Rust `AppendChunkAndDeltaRequest` to its proto form for
/// inter-node forwarding (#111). The inverse of the
/// `append_chunk_and_delta` handler's parse — a follower gateway uses
/// this to re-issue an append against the shard leader's `LogService`.
#[must_use]
pub fn append_chunk_and_delta_request_to_proto(
    req: &crate::traits::AppendChunkAndDeltaRequest,
) -> ProtoChunkAppendReq {
    let d = &req.delta;
    ProtoChunkAppendReq {
        shard_id: Some(kiseki_proto::v1::ShardId {
            value: d.shard_id.0.to_string(),
        }),
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: d.tenant_id.0.to_string(),
        }),
        operation: domain_op_to_proto(d.operation),
        timestamp: Some(to_proto_timestamp(&d.timestamp)),
        hashed_key: d.hashed_key.to_vec(),
        chunk_refs: d.chunk_refs.iter().map(chunk_ref_to_proto).collect(),
        payload: d.payload.clone(),
        has_inline_data: d.has_inline_data,
        new_chunks: req
            .new_chunks
            .iter()
            .map(|n| kiseki_proto::v1::NewChunkMeta {
                chunk_id: n.chunk_id.to_vec(),
                placement: n.placement.clone(),
                original_len: n.original_len,
            })
            .collect(),
        // #129 — inline small-file ciphertexts (ADR-030 §2 chunk_id key).
        inline_payloads: req
            .inline_payloads
            .iter()
            .map(|(cid, bytes)| kiseki_proto::v1::InlinePayload {
                chunk_id: cid.0.to_vec(),
                bytes: bytes.clone(),
            })
            .collect(),
        perspective_seq: None,
        under: Vec::new(),
    }
}

/// The leases that a forwarded append is made under.
fn leases_of(under: &[kiseki_proto::v1::ChangeLease]) -> Result<Vec<LeaseProof>, String> {
    let of = |lease: &kiseki_proto::v1::ChangeLease| {
        let id = |bytes: &[u8]| uuid::Uuid::from_slice(bytes).map_err(|e| e.to_string());
        Ok(LeaseProof {
            file: LeasedFile {
                namespace: id(&lease.namespace_id)?,
                file: id(&lease.file_id)?,
            },
            id: id(&lease.lease_id)?,
            token: lease.token,
        })
    };
    under.iter().map(of).collect()
}

/// The answer to an [`crate::traits::LogOps::append_once`] that was sent here.
///
/// # Errors
/// The refusal of it.
fn once_to_proto(placed: Result<Placed, LogError>) -> Result<AppendDeltaResponse, LogError> {
    let answer = |at: SequenceNumber, ruled_out| AppendDeltaResponse {
        sequence: at.0,
        ruled_out,
        fenced: None,
    };
    match placed {
        Ok(Placed::In(at)) => Ok(answer(at, false)),
        Ok(Placed::RuledOut(at)) => Ok(answer(at, true)),
        // Not as a status: whoever sent it has to tell it from every other refusal.
        Err(LogError::LeaseFenced {
            current,
            taken_before,
        }) => Ok(AppendDeltaResponse {
            fenced: Some(kiseki_proto::v1::LeaseRefusal {
                current,
                taken_before: match taken_before {
                    TakenBefore::Yes => Some(true),
                    TakenBefore::No => Some(false),
                    TakenBefore::NotKnown => None,
                },
            }),
            ..AppendDeltaResponse::default()
        }),
        Err(e) => Err(e),
    }
}

/// What the leader answered to an append that enters the log once.
///
/// # Errors
/// [`LogError::LeaseFenced`].
pub fn once_from_proto(answer: &AppendDeltaResponse) -> Result<Placed, LogError> {
    let at = SequenceNumber(answer.sequence);
    match &answer.fenced {
        Some(refusal) => Err(LogError::LeaseFenced {
            current: refusal.current,
            taken_before: match refusal.taken_before {
                Some(true) => TakenBefore::Yes,
                Some(false) => TakenBefore::No,
                None => TakenBefore::NotKnown,
            },
        }),
        None if answer.ruled_out => Ok(Placed::RuledOut(at)),
        None => Ok(Placed::In(at)),
    }
}

/// [`append_chunk_and_delta_request_to_proto`] of an append that enters the log
/// once ([`crate::traits::LogOps::append_once`]).
#[must_use]
pub fn append_once_to_proto(
    req: &crate::traits::AppendChunkAndDeltaRequest,
    seq: crate::intent::PerspectiveSeq,
    under: &[LeaseProof],
) -> ProtoChunkAppendReq {
    let under = under.iter().map(|proof| kiseki_proto::v1::ChangeLease {
        namespace_id: proof.file.namespace.as_bytes().to_vec(),
        file_id: proof.file.file.as_bytes().to_vec(),
        lease_id: proof.id.as_bytes().to_vec(),
        token: proof.token,
    });
    ProtoChunkAppendReq {
        under: under.collect(),
        perspective_seq: Some(kiseki_proto::v1::HybridLogicalClock {
            physical_ms: seq.0.physical_ms,
            logical: seq.0.logical,
            node_id: seq.0.node_id.0,
        }),
        ..append_chunk_and_delta_request_to_proto(req)
    }
}

/// Decode a proto `AppendChunkAndDeltaRequest` into its domain form.
///
/// The inverse of [`append_chunk_and_delta_request_to_proto`], factored
/// out of the `LogService::append_chunk_and_delta` handler so the
/// ADR-047 durable [`crate::intent::FjallIntentStore`] can round-trip an
/// intent's built append through the proto wire form without depending
/// on tonic. Returns `Err(String)` (a human-readable reason) so the
/// handler can map it to `Status::invalid_argument` while non-tonic
/// callers (the intent decoder) surface it as a codec error.
///
/// # Errors
/// Returns `Err` with a description when a required field is missing or
/// a fixed-width field (`shard_id`, `tenant_id`, `hashed_key`,
/// `chunk_id`, `operation`, `timestamp`) is malformed.
pub fn proto_to_append_chunk_and_delta(
    req: ProtoChunkAppendReq,
) -> Result<crate::traits::AppendChunkAndDeltaRequest, String> {
    let shard_id = {
        let s = req.shard_id.ok_or("shard_id required")?;
        let uuid = uuid::Uuid::parse_str(&s.value).map_err(|e| format!("invalid shard_id: {e}"))?;
        ShardId(uuid)
    };
    let tenant_id = req.tenant_id.ok_or("tenant_id required")?;
    let org_id =
        uuid::Uuid::parse_str(&tenant_id.value).map_err(|e| format!("invalid tenant_id: {e}"))?;
    let operation = proto_op_to_domain_str(req.operation)?;
    let timestamp = from_proto_timestamp_str(req.timestamp)?;
    let hashed_key: [u8; 32] = req
        .hashed_key
        .try_into()
        .map_err(|_| "hashed_key must be 32 bytes".to_string())?;
    let chunk_refs = req
        .chunk_refs
        .into_iter()
        .map(chunk_ref_from_proto)
        .collect::<Result<Vec<_>, &str>>()
        .map_err(str::to_owned)?;
    let new_chunks: Vec<crate::raft_store::NewChunkMeta> = req
        .new_chunks
        .into_iter()
        .map(|n| {
            let chunk_id: [u8; 32] = n
                .chunk_id
                .try_into()
                .map_err(|_| "new_chunks.chunk_id must be 32 bytes".to_string())?;
            Ok(crate::raft_store::NewChunkMeta {
                chunk_id,
                placement: n.placement,
                original_len: n.original_len,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    // #129 — inline small-file ciphertexts.
    let inline_payloads: Vec<(ChunkId, Vec<u8>)> = req
        .inline_payloads
        .into_iter()
        .map(|p| {
            let chunk_id: [u8; 32] = p
                .chunk_id
                .try_into()
                .map_err(|_| "inline_payloads.chunk_id must be 32 bytes".to_string())?;
            Ok((ChunkId(chunk_id), p.bytes))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(crate::traits::AppendChunkAndDeltaRequest {
        delta: crate::traits::AppendDeltaRequest {
            shard_id,
            tenant_id: OrgId(org_id),
            operation,
            timestamp,
            hashed_key,
            chunk_refs,
            payload: req.payload,
            has_inline_data: req.has_inline_data,
        },
        new_chunks,
        inline_payloads,
    })
}

/// I-L7: a delta payload another node sent must be sealed. This log stores
/// what it is sent, and its own node seals before it appends
/// (`kiseki-composition`'s `SealedLog`); a sender that did not would put
/// object names on every replica's device. Only the header can be checked:
/// the log holds no key.
pub(crate) fn require_sealed(payload: &[u8]) -> Result<(), &'static str> {
    kiseki_crypto::delta_payload::parse_sealed_delta(payload)
        .map(|_| ())
        .map_err(|_| "delta payload is not sealed (I-L7)")
}

/// The operation of a delta another node sent, here or in a write intent.
/// It carries clients' writes. A `NamespaceCreate` sets a namespace's owner and
/// policy on every node, so a node certificate that could send one would change
/// both with no record (I-A7, D41). No forwarding path sends it.
fn proto_op_to_domain_str(op: i32) -> Result<crate::delta::OperationType, String> {
    match op {
        1 => Ok(crate::delta::OperationType::Create),
        2 => Ok(crate::delta::OperationType::Update),
        3 => Ok(crate::delta::OperationType::Delete),
        4 => Ok(crate::delta::OperationType::Rename),
        5 => Ok(crate::delta::OperationType::SetAttribute),
        6 => Ok(crate::delta::OperationType::Finalize),
        7 => Err(
            "a NamespaceCreate delta is appended only by the node that decides it, which \
             records it (I-A7)"
                .into(),
        ),
        8 => Ok(crate::delta::OperationType::MigrateChunkLocations),
        9 | 10 => Err("only a shard's own log cuts or opens it (ADR-033 §3a)".into()),
        _ => Err(format!("unknown operation type: {op}")),
    }
}

/// `from_proto_timestamp` with a `String` error, for the tonic-free
/// [`proto_to_append_chunk_and_delta`] decode path.
fn from_proto_timestamp_str(
    ts: Option<kiseki_proto::v1::DeltaTimestamp>,
) -> Result<kiseki_common::time::DeltaTimestamp, String> {
    let ts = ts.ok_or("timestamp required")?;
    let hlc = ts.hlc.ok_or("timestamp.hlc required")?;
    let wall = ts.wall.ok_or("timestamp.wall required")?;
    Ok(kiseki_common::time::DeltaTimestamp {
        hlc: kiseki_common::time::HybridLogicalClock {
            physical_ms: hlc.physical_ms,
            logical: hlc.logical,
            node_id: kiseki_common::ids::NodeId(hlc.node_id),
        },
        wall: kiseki_common::time::WallTime {
            millis_since_epoch: wall.millis_since_epoch,
            timezone: wall.timezone,
        },
        quality: match ts.quality {
            2 => kiseki_common::time::ClockQuality::Ptp,
            3 => kiseki_common::time::ClockQuality::Gps,
            4 => kiseki_common::time::ClockQuality::Unsync,
            _ => kiseki_common::time::ClockQuality::Ntp,
        },
    })
}

fn domain_op_to_proto(op: crate::delta::OperationType) -> i32 {
    match op {
        crate::delta::OperationType::Create => 1,
        crate::delta::OperationType::Update => 2,
        crate::delta::OperationType::Delete => 3,
        crate::delta::OperationType::Rename => 4,
        crate::delta::OperationType::SetAttribute => 5,
        crate::delta::OperationType::Finalize => 6,
        crate::delta::OperationType::NamespaceCreate => 7,
        crate::delta::OperationType::MigrateChunkLocations => 8,
        crate::delta::OperationType::ShardCut => 9,
        crate::delta::OperationType::ShardBirth => 10,
        crate::delta::OperationType::ShardJoin => 11,
        crate::delta::OperationType::ShardLeave => 12,
        crate::delta::OperationType::Nothing => 13,
    }
}

fn proto_shard_state(state: crate::shard::ShardState) -> i32 {
    match state {
        crate::shard::ShardState::Healthy => 1,
        crate::shard::ShardState::Election => 2,
        crate::shard::ShardState::QuorumLost => 3,
        crate::shard::ShardState::Splitting => 4,
        crate::shard::ShardState::Maintenance => 5,
        crate::shard::ShardState::Merging => 6,
        crate::shard::ShardState::Retiring => 7,
    }
}

#[allow(clippy::result_large_err)]
fn extract_shard_id(proto: Option<kiseki_proto::v1::ShardId>) -> Result<ShardId, Status> {
    let s = proto.ok_or_else(|| Status::invalid_argument("shard_id required"))?;
    let uuid = uuid::Uuid::parse_str(&s.value)
        .map_err(|e| Status::invalid_argument(format!("invalid shard_id: {e}")))?;
    Ok(ShardId(uuid))
}

fn to_proto_timestamp(
    ts: &kiseki_common::time::DeltaTimestamp,
) -> kiseki_proto::v1::DeltaTimestamp {
    kiseki_proto::v1::DeltaTimestamp {
        hlc: Some(kiseki_proto::v1::HybridLogicalClock {
            physical_ms: ts.hlc.physical_ms,
            logical: ts.hlc.logical,
            node_id: ts.hlc.node_id.0,
        }),
        wall: Some(kiseki_proto::v1::WallTime {
            millis_since_epoch: ts.wall.millis_since_epoch,
            timezone: ts.wall.timezone.clone(),
        }),
        quality: match ts.quality {
            kiseki_common::time::ClockQuality::Ntp => 1,
            kiseki_common::time::ClockQuality::Ptp => 2,
            kiseki_common::time::ClockQuality::Gps => 3,
            kiseki_common::time::ClockQuality::Unsync => 4,
        },
    }
}

#[allow(clippy::result_large_err)]
fn from_proto_timestamp(
    ts: Option<kiseki_proto::v1::DeltaTimestamp>,
) -> Result<kiseki_common::time::DeltaTimestamp, Status> {
    let ts = ts.ok_or_else(|| Status::invalid_argument("timestamp required"))?;
    let hlc = ts
        .hlc
        .ok_or_else(|| Status::invalid_argument("timestamp.hlc required"))?;
    let wall = ts
        .wall
        .ok_or_else(|| Status::invalid_argument("timestamp.wall required"))?;
    Ok(kiseki_common::time::DeltaTimestamp {
        hlc: kiseki_common::time::HybridLogicalClock {
            physical_ms: hlc.physical_ms,
            logical: hlc.logical,
            node_id: kiseki_common::ids::NodeId(hlc.node_id),
        },
        wall: kiseki_common::time::WallTime {
            millis_since_epoch: wall.millis_since_epoch,
            timezone: wall.timezone,
        },
        quality: match ts.quality {
            2 => kiseki_common::time::ClockQuality::Ptp,
            3 => kiseki_common::time::ClockQuality::Gps,
            4 => kiseki_common::time::ClockQuality::Unsync,
            _ => kiseki_common::time::ClockQuality::Ntp,
        },
    })
}

fn domain_delta_to_proto(d: &crate::delta::Delta) -> kiseki_proto::v1::Delta {
    kiseki_proto::v1::Delta {
        header: Some(kiseki_proto::v1::DeltaHeader {
            sequence: d.header.sequence.0,
            shard_id: Some(kiseki_proto::v1::ShardId {
                value: d.header.shard_id.0.to_string(),
            }),
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: d.header.tenant_id.0.to_string(),
            }),
            operation: domain_op_to_proto(d.header.operation),
            timestamp: Some(to_proto_timestamp(&d.header.timestamp)),
            hashed_key: d.header.hashed_key.to_vec(),
            tombstone: d.header.tombstone,
            chunk_refs: d.header.chunk_refs.iter().map(chunk_ref_to_proto).collect(),
            payload_size: d.header.payload_size,
            has_inline_data: d.header.has_inline_data,
        }),
        payload: Some(kiseki_proto::v1::DeltaPayload {
            ciphertext: d.payload.ciphertext.clone(),
            auth_tag: d.payload.auth_tag.clone(),
            nonce: d.payload.nonce.clone(),
            system_epoch: d
                .payload
                .system_epoch
                .map(|e| kiseki_proto::v1::KeyEpoch { value: e }),
            tenant_epoch: d
                .payload
                .tenant_epoch
                .map(|e| kiseki_proto::v1::KeyEpoch { value: e }),
            tenant_wrapped_material: d.payload.tenant_wrapped_material.clone(),
        }),
    }
}

/// Tonic interceptor for tenant identity validation (I-Auth1, I-T1).
///
/// When mTLS is configured, extracts the tenant `OrgId` from the client
/// certificate's OU or SPIFFE SAN and attaches it to the request
/// extensions. RPCs then verify the request's `tenant_id` matches.
///
/// Currently a no-op pass-through — returns `Ok(req)` unconditionally.
/// Wire via `tonic::service::interceptor(LogServiceServer::new(...), auth_interceptor)`.
#[allow(clippy::result_large_err)]
pub fn auth_interceptor(req: Request<()>) -> Result<Request<()>, Status> {
    // TODO: Extract OrgId from tonic::Request::peer_certs() when mTLS active.
    // For now, pass through all requests (development mode).
    Ok(req)
}
#[tonic::async_trait]
impl LogService for LogGrpc {
    async fn append_delta(
        &self,
        request: Request<ProtoAppendReq>,
    ) -> Result<Response<AppendDeltaResponse>, Status> {
        let _s = kiseki_tracing::span("LogService.AppendDelta");
        let req = request.into_inner();
        let shard_id = extract_shard_id(req.shard_id)?;
        let tenant_id = req
            .tenant_id
            .ok_or_else(|| Status::invalid_argument("tenant_id required"))?;
        let org_id = uuid::Uuid::parse_str(&tenant_id.value)
            .map_err(|e| Status::invalid_argument(format!("invalid tenant_id: {e}")))?;
        let operation = proto_op_to_domain(req.operation)?;
        let timestamp = from_proto_timestamp(req.timestamp)?;

        let hashed_key: [u8; 32] = req
            .hashed_key
            .try_into()
            .map_err(|_| Status::invalid_argument("hashed_key must be 32 bytes"))?;

        let chunk_refs = req
            .chunk_refs
            .into_iter()
            .map(chunk_ref_from_proto)
            .collect::<Result<Vec<_>, &str>>()
            .map_err(Status::invalid_argument)?;

        require_sealed(&req.payload).map_err(Status::invalid_argument)?;
        let domain_req = crate::traits::AppendDeltaRequest {
            shard_id,
            tenant_id: OrgId(org_id),
            operation,
            timestamp,
            hashed_key,
            chunk_refs,
            payload: req.payload,
            has_inline_data: req.has_inline_data,
        };

        let seq = self
            .ops
            .append_delta(domain_req)
            .await
            .map_err(|e| to_status(&e))?;
        Ok(Response::new(AppendDeltaResponse {
            sequence: seq.0,
            ruled_out: false,
            fenced: None,
        }))
    }

    // #111: leader-side commit of a forwarded `ChunkAndDelta`. The
    // follower gateway re-issues its already-built append here; this
    // node (the shard leader) runs `append_chunk_and_delta` locally,
    // which `client_write`s and replicates to all members.
    async fn append_chunk_and_delta(
        &self,
        request: Request<ProtoChunkAppendReq>,
    ) -> Result<Response<AppendDeltaResponse>, Status> {
        let _s = kiseki_tracing::span("LogService.AppendChunkAndDelta");
        let req = request.into_inner();
        let once = req.perspective_seq.map(|seq| {
            crate::intent::PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                physical_ms: seq.physical_ms,
                logical: seq.logical,
                node_id: kiseki_common::ids::NodeId(seq.node_id),
            })
        });
        let under = leases_of(&req.under).map_err(Status::invalid_argument)?;
        let domain_req = proto_to_append_chunk_and_delta(req).map_err(Status::invalid_argument)?;
        require_sealed(&domain_req.delta.payload).map_err(Status::invalid_argument)?;
        if let Some(seq) = once {
            let placed = self.ops.append_once(domain_req, seq, under).await;
            let answer = once_to_proto(placed).map_err(|e| to_status(&e))?;
            return Ok(Response::new(answer));
        }
        if !under.is_empty() {
            let why = "an append under a lease has a sequence of its own";
            return Err(Status::invalid_argument(why));
        }
        let seq = self
            .ops
            .append_chunk_and_delta(domain_req)
            .await
            .map_err(|e| to_status(&e))?;
        Ok(Response::new(AppendDeltaResponse {
            sequence: seq.0,
            ruled_out: false,
            fenced: None,
        }))
    }

    async fn read_deltas(
        &self,
        request: Request<ProtoReadReq>,
    ) -> Result<Response<ReadDeltasResponse>, Status> {
        let _s = kiseki_tracing::span("LogService.ReadDeltas");
        let req = request.into_inner();
        let shard_id = extract_shard_id(req.shard_id)?;

        let domain_req = crate::traits::ReadDeltasRequest {
            shard_id,
            from: SequenceNumber(req.from),
            to: SequenceNumber(req.to),
        };

        let deltas = self
            .ops
            .read_deltas(domain_req)
            .await
            .map_err(|e| to_status(&e))?;
        // Server-side cap: max 1000 deltas per response to prevent OOM.
        let capped = if deltas.len() > 1000 {
            &deltas[..1000]
        } else {
            &deltas
        };
        let proto_deltas: Vec<_> = capped.iter().map(domain_delta_to_proto).collect();

        Ok(Response::new(ReadDeltasResponse {
            deltas: proto_deltas,
        }))
    }

    async fn shard_health(
        &self,
        request: Request<ShardHealthRequest>,
    ) -> Result<Response<ShardHealthResponse>, Status> {
        let _s = kiseki_tracing::span("LogService.ShardHealth");
        let req = request.into_inner();
        let shard_id = extract_shard_id(req.shard_id)?;

        let info = self
            .ops
            .shard_health(shard_id)
            .await
            .map_err(|e| to_status(&e))?;

        let proto_info = kiseki_proto::v1::ShardInfo {
            shard_id: Some(kiseki_proto::v1::ShardId {
                value: info.shard_id.0.to_string(),
            }),
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: info.tenant_id.0.to_string(),
            }),
            namespace_id: None,
            raft_members: info
                .raft_members
                .iter()
                .map(|n| kiseki_proto::v1::NodeId { value: n.0 })
                .collect(),
            leader: info.leader.map(|n| kiseki_proto::v1::NodeId { value: n.0 }),
            tip: info.tip.0,
            state: proto_shard_state(info.state),
            split_config: None,
            split_boundary: Vec::new(),
            split_new_shard: None,
        };

        Ok(Response::new(ShardHealthResponse {
            info: Some(proto_info),
        }))
    }

    async fn set_maintenance(
        &self,
        request: Request<SetMaintenanceRequest>,
    ) -> Result<Response<SetMaintenanceResponse>, Status> {
        let _s = kiseki_tracing::span("LogService.SetMaintenance");
        // I-A7: recorded before the shard changes state, and refused if it
        // cannot be.
        let recorder = self.maintenance_recorder.as_ref().ok_or_else(|| {
            Status::failed_precondition(
                "SetMaintenance refused: no audit log is wired to record it (I-A7)",
            )
        })?;
        let peer_cert = request
            .peer_certs()
            .and_then(|c| c.first().map(|l| l.as_ref().to_vec()));
        let req = request.into_inner();
        let shard_id = extract_shard_id(req.shard_id)?;
        let tenant = self
            .ops
            .shard_health(shard_id)
            .await
            .map_err(|e| to_status(&e))?
            .tenant_id;
        let ops = std::sync::Arc::clone(&self.ops);
        let change = Box::pin(async move {
            ops.set_maintenance(shard_id, req.enabled)
                .await
                .map_err(|e| to_status(&e))
        });
        recorder
            .recorded(peer_cert, shard_id, tenant, req.enabled, change)
            .await?;
        Ok(Response::new(SetMaintenanceResponse {}))
    }

    // Phase 16c / I-C2 — leader-side commit of a forwarded cluster
    // refcount decrement (#111, delete half). The follower gateway
    // whose local `client_write` hit `ForwardToLeader` re-issues the
    // decrement here; this node (the shard leader) `client_write`s it
    // locally and replicates to all members. Loop-safe: if THIS node
    // also lost leadership, the typed error maps to `unavailable` via
    // `to_status` — the caller does NOT chain another forward.
    async fn decrement_chunk_refcount(
        &self,
        request: Request<DecrementChunkRefcountRequest>,
    ) -> Result<Response<DecrementChunkRefcountResponse>, Status> {
        let _s = kiseki_tracing::span("LogService.DecrementChunkRefcount");
        let req = request.into_inner();
        let shard_id = extract_shard_id(req.shard_id)?;
        let tenant_id = req
            .tenant_id
            .ok_or_else(|| Status::invalid_argument("tenant_id required"))?;
        let org_id = uuid::Uuid::parse_str(&tenant_id.value)
            .map_err(|e| Status::invalid_argument(format!("invalid tenant_id: {e}")))?;
        let chunk_id: [u8; 32] = req
            .chunk_id
            .ok_or_else(|| Status::invalid_argument("chunk_id required"))?
            .value
            .try_into()
            .map_err(|_| Status::invalid_argument("chunk_id must be 32 bytes"))?;

        let tombstoned = self
            .ops
            .decrement_chunk_refcount(shard_id, OrgId(org_id), ChunkId(chunk_id))
            .await
            .map_err(|e| to_status(&e))?;
        Ok(Response::new(DecrementChunkRefcountResponse { tombstoned }))
    }
}

/// ADR-003 Rev 2: a chunk reference crosses the wire with its wrapped
/// secret, copied unread.
fn chunk_ref_to_proto(c: &kiseki_common::ids::ChunkRef) -> kiseki_proto::v1::ChunkRef {
    kiseki_proto::v1::ChunkRef {
        chunk_id: Some(kiseki_proto::v1::ChunkId {
            value: c.chunk_id.0.to_vec(),
        }),
        offset: 0,
        length: 0,
        wrapped_secret: c.wrapped_secret.clone(),
    }
}

fn chunk_ref_from_proto(
    c: kiseki_proto::v1::ChunkRef,
) -> Result<kiseki_common::ids::ChunkRef, &'static str> {
    let bytes: [u8; 32] = c
        .chunk_id
        .ok_or("chunk_ref without chunk_id")?
        .value
        .try_into()
        .map_err(|_| "chunk_id must be 32 bytes")?;
    Ok(kiseki_common::ids::ChunkRef::new(
        ChunkId(bytes),
        c.wrapped_secret,
    ))
}

#[cfg(test)]
mod remote_operation_tests {
    use super::*;
    use crate::delta::OperationType;

    #[test]
    fn a_remote_node_cannot_append_a_namespace_creation() {
        let creation = domain_op_to_proto(OperationType::NamespaceCreate);
        let refused = proto_op_to_domain(creation).unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused:?}");
        assert!(refused.message().contains("I-A7"), "{refused:?}");
        // The other two ways in: a forwarded append and a write intent.
        let mut sent = kiseki_proto::v1::AppendChunkAndDeltaRequest {
            shard_id: Some(kiseki_proto::v1::ShardId {
                value: uuid::Uuid::from_u128(1).to_string(),
            }),
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: uuid::Uuid::from_u128(1).to_string(),
            }),
            operation: domain_op_to_proto(OperationType::Create),
            timestamp: Some(kiseki_proto::v1::DeltaTimestamp {
                hlc: Some(kiseki_proto::v1::HybridLogicalClock::default()),
                wall: Some(kiseki_proto::v1::WallTime::default()),
                quality: 1,
            }),
            hashed_key: vec![0; 32],
            ..Default::default()
        };
        proto_to_append_chunk_and_delta(sent.clone()).unwrap();
        sent.operation = creation;
        let refused = proto_to_append_chunk_and_delta(sent).unwrap_err();
        assert!(refused.contains("I-A7"), "{refused}");
        for op in [
            OperationType::Create,
            OperationType::Update,
            OperationType::Delete,
            OperationType::Rename,
            OperationType::SetAttribute,
            OperationType::Finalize,
            OperationType::MigrateChunkLocations,
        ] {
            assert_eq!(proto_op_to_domain(domain_op_to_proto(op)).unwrap(), op);
        }
    }
}

#[cfg(test)]
mod once_tests {
    use super::*;
    use crate::intent::test_intent;
    use kiseki_crypto::{aead::Aead, delta_payload::seal_delta_payload, keys};

    /// `I-L16`: the leader takes a forwarded append once, by the sequence that
    /// came with it, and says when it cannot tell any more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forwarded_append_enters_once() {
        let (shard, tenant) = (ShardId(uuid::Uuid::from_u128(5)), OrgId(uuid::Uuid::nil()));
        let peers = std::collections::BTreeMap::new();
        let raft = std::sync::Arc::new(crate::RaftShardStore::new(1, peers, None));
        let config = crate::shard::ShardConfig::default();
        raft.create_shard(shard, tenant, kiseki_common::ids::NodeId(1), config, None);
        raft.initialize_shard_async(shard).await.unwrap();
        while raft.shard_leader(shard).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let epoch = kiseki_common::tenancy::KeyEpoch(1);
        let master = keys::SystemMasterKey::new([9; 32], epoch);
        let kek = keys::TenantKek::new([8; 32], epoch);
        let mut append = test_intent(1).append;
        (append.delta.shard_id, append.delta.tenant_id) = (shard, tenant);
        append.delta.payload = seal_delta_payload(&Aead::new(), &master, &kek, b"x").unwrap();
        let seq = test_intent(crate::voter::wall_ms()).perspective_seq;

        let service = LogGrpc::new(std::sync::Arc::clone(&raft) as _);
        let send = async || {
            let request = Request::new(append_once_to_proto(&append, seq, &[]));
            let answer = service.append_chunk_and_delta(request).await;
            let answer = answer.unwrap().into_inner();
            (answer.sequence, answer.ruled_out)
        };
        assert_eq!(send().await, (1, false));
        assert_eq!(send().await, (1, false));
        let store = raft.get_shard(shard).unwrap();
        store.settle_for_test(seq).await;
        assert_eq!(send().await, (1, true));
        // `I-NG12`: the sender hears why it was refused, and not as a text.
        let file = LeasedFile::new(
            kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(1)),
            uuid::Uuid::from_u128(2),
        );
        let lease = LeaseProof {
            file,
            id: uuid::Uuid::from_u128(3),
            token: 4,
        };
        for (at, taken_before) in [
            (seq, TakenBefore::NotKnown),
            (
                test_intent(crate::voter::wall_ms()).perspective_seq,
                TakenBefore::No,
            ),
        ] {
            let under = Request::new(append_once_to_proto(&append, at, &[lease]));
            let answer = service.append_chunk_and_delta(under).await;
            let answer = once_from_proto(&answer.unwrap().into_inner());
            assert!(
                matches!(answer, Err(LogError::LeaseFenced { current: 0, taken_before: t }) if t == taken_before),
                "{answer:?}"
            );
        }
        let mut without = append_once_to_proto(&append, seq, &[lease]);
        without.perspective_seq = None;
        let answer = service.append_chunk_and_delta(Request::new(without)).await;
        assert_eq!(answer.unwrap_err().code(), tonic::Code::InvalidArgument);
        // Without a sequence it is an append like any other.
        let plain = append_chunk_and_delta_request_to_proto(&append);
        let plain = service.append_chunk_and_delta(Request::new(plain)).await;
        assert_eq!(plain.unwrap().into_inner().sequence, 2);
        // Its runtimes must not end in async code.
        std::mem::forget(raft);
    }
}
