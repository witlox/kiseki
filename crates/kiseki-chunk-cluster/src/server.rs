//! gRPC `ClusterChunkService` server implementation.
//!
//! Phase 16a step 5. Receives `PutFragment` / `GetFragment` /
//! `DeleteFragment` / `HasFragment` from peer leaders and delegates
//! to a *local* [`AsyncChunkOps`] (typically the `SyncBridge`-wrapped
//! `ChunkStore` of this node — never the [`ClusteredChunkStore`],
//! which would recurse fan-out into infinity).
//!
//! The SAN-role check ([`crate::auth::verify_fabric_san`]) lives at
//! the gRPC interceptor seam ([`fabric_san_interceptor`]) so it
//! runs before *any* method here is invoked. A leaked tenant cert
//! cannot reach this code path.
//!
//! Replication-N only for 16a — every peer holds the whole envelope
//! at `fragment_index = 0`. EC fragment distribution lands in 16b.

use std::sync::Arc;

use kiseki_chunk::{AsyncChunkOps, ChunkError, FragmentSet, StoredSet, WHOLE_COPY};
use kiseki_common::ids::{ChunkId as RustChunkId, OrgId as RustOrgId};
use kiseki_crypto::envelope::Envelope as RustEnvelope;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::cluster_chunk_service_server::{
    ClusterChunkService, ClusterChunkServiceServer,
};
use tonic::{Request, Response, Status};

use crate::auth::{verify_fabric_san, FabricAuthError};
use crate::peer::{ResealStep, Resealed};

/// Test-only knobs surfaced via admin endpoints (see
/// `kiseki-server::admin`). Process-global because the chunk-cluster
/// server is per-process. Keep them OFF in production — admin
/// endpoints that toggle them are gated behind a debug build / env
/// flag at the runtime layer.
pub(crate) static FABRIC_SLOW_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(crate) static FABRIC_DENY_INCOMING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set the per-RPC slow-down for incoming `PutFragment` calls.
/// `ms = 0` disables. Test-only — the admin endpoint that toggles
/// this is gated by `KISEKI_ENABLE_TEST_KNOBS`.
pub fn set_fabric_slow_ms(ms: u64) {
    FABRIC_SLOW_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// Toggle whether incoming `PutFragment` is refused with
/// `Unavailable`. Test-only.
pub fn set_fabric_deny_incoming(deny: bool) {
    FABRIC_DENY_INCOMING.store(deny, std::sync::atomic::Ordering::Relaxed);
}

/// gRPC handler wrapping a *local* async chunk store.
pub struct ClusterChunkServer {
    local: Arc<dyn AsyncChunkOps>,
    /// Default pool used when a request omits the optional `pool_id`.
    /// 16a ships a single pool per node; 16b's defaults table makes
    /// this per-tenant.
    default_pool: String,
    /// ADR-025 W4 — per-shard maintenance flag store. When set,
    /// `PutFragment` returns `FailedPrecondition` so operators can
    /// drain in-flight work before reconfiguration. `None` (default)
    /// means no maintenance gating (back-compat for callers that
    /// haven't wired the W4 flag).
    maintenance: Option<(
        Arc<crate::maintenance::MaintenanceMode>,
        kiseki_common::ids::ShardId,
    )>,
    /// Optional fabric metrics — when wired, every `PutFragment`
    /// observes its `decode` and `write_chunk` phase durations on
    /// the server side. The 2026-05-04 GCP perf cluster left fabric
    /// PUT latency invisible at the receiver; with this set, an
    /// operator can subtract receiver phases from the sender's
    /// `transport` phase to derive the network-only component.
    metrics: Option<Arc<crate::FabricMetrics>>,
    /// Under which epoch this node seals now. `None`: it cannot tell.
    seals_under: Option<SealsUnder>,
}

/// Says the epoch of the system key that a node seals under, if it has one.
pub type SealsUnder = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

impl ClusterChunkServer {
    /// Build a server delegating to `local`.
    #[must_use]
    pub fn new(local: Arc<dyn AsyncChunkOps>, default_pool: impl Into<String>) -> Self {
        Self {
            local,
            default_pool: default_pool.into(),
            maintenance: None,
            metrics: None,
            seals_under: None,
        }
    }

    /// Without it, nothing is sealed again in a cluster with this node.
    #[must_use]
    pub fn with_seals_under(mut self, seals_under: SealsUnder) -> Self {
        self.seals_under = Some(seals_under);
        self
    }

    /// Builder: attach the fabric metrics so receiver-side
    /// `PutFragment` phases (`decode`, `write_chunk`) populate
    /// `kiseki_fabric_put_recv_phase_duration_seconds`. Without
    /// this, the histogram registers but never observes — exactly
    /// the trap that `gateway_request_duration` fell into before
    /// the 2026-05-04 wiring sweep. Tests + library callers that
    /// don't wire metrics see a no-op.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<crate::FabricMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Builder: attach the per-shard maintenance flag store
    /// (ADR-025 W4). `shard` is the shard id served by this
    /// node — `PutFragment` is gated on
    /// `maintenance.is_in_maintenance(shard)`. Without this
    /// builder, write gating is a no-op.
    #[must_use]
    pub fn with_maintenance(
        mut self,
        maintenance: Arc<crate::maintenance::MaintenanceMode>,
        shard: kiseki_common::ids::ShardId,
    ) -> Self {
        self.maintenance = Some((maintenance, shard));
        self
    }

    /// Wrap into a tonic server ready to be added to a `Router`.
    /// The returned server has **no** SAN-role interceptor — useful
    /// for plaintext / single-node test setups.
    #[must_use]
    pub fn into_tonic_server(self) -> ClusterChunkServiceServer<Self> {
        ClusterChunkServiceServer::new(self)
            .max_decoding_message_size(crate::peer::FABRIC_MAX_MESSAGE_BYTES)
    }

    /// Produce a handle suitable for the TCP-framed fabric listener
    /// to share with the gRPC adapter. All internal references are
    /// already `Arc<>` / `Clone` types, so this is a cheap clone of
    /// handles — the same `local` ops and the same metrics. A fragment arriving on either transport
    /// hits the same backend state.
    ///
    /// Used at runtime startup to wire one handler into both the
    /// tonic gRPC service and the TCP-framed listener simultaneously
    /// (rolling-upgrade posture; ADR-042 §2.2).
    #[must_use]
    pub fn clone_for_tcp_framed_handler(&self) -> Self {
        Self {
            local: Arc::clone(&self.local),
            default_pool: self.default_pool.clone(),
            maintenance: self.maintenance.clone(),
            metrics: self.metrics.clone(),
            seals_under: self.seals_under.clone(),
        }
    }

    /// `default_pool` accessor — used by the TCP-framed adapter
    /// when the wire didn't carry a pool hint. The other shared
    /// state (local ops, metrics) is reached
    /// through the `handle_*` methods below; this is the one piece
    /// the codec needs to see before calling the handler.
    pub(crate) fn default_pool_for_tcp_framed(&self) -> &str {
        &self.default_pool
    }

    /// A `PutFragment` request that began at `since` is an envelope now.
    pub(crate) fn decoded(&self, since: std::time::Instant) {
        if let Some(m) = self.metrics.as_ref() {
            m.observe_put_recv("decode", since.elapsed());
        }
    }

    // ---- shared handlers (used by both gRPC and TCP-framed adapters) ----
    //
    // These are the core verb bodies extracted from the gRPC method
    // impls. Both transport adapters delegate to them so the storage
    // path is identical regardless of which wire delivered the call.
    //
    // Test knobs (FABRIC_SLOW_MS, FABRIC_DENY_INCOMING, maintenance)
    // are NOT applied here — they live in the gRPC adapter, which is
    // what the BDD harness drives. When the harness learns TCP-framed
    // (followup #350), move them into a shared pre-check that runs
    // before these handlers.

    /// Shared handler for `PutFragment`. Stores the fragment via the
    /// local chunk store and observes the receiver-side write histogram.
    ///
    /// Returns `Ok(true)` when a fresh copy was stored, `Ok(false)`
    /// on dedup. `Err(ChunkError)` on I/O or capacity failures.
    ///
    /// # Errors
    /// `ChunkError::Io` / `PoolFull` on local-write failure. The
    /// adapter maps to its wire's status type.
    pub(crate) async fn handle_put_fragment(
        &self,
        fragment_index: u32,
        pool: String,
        envelope: kiseki_crypto::envelope::Envelope,
    ) -> Result<bool, ChunkError> {
        let write_started = std::time::Instant::now();
        let stored = if fragment_index == WHOLE_COPY {
            self.local.write_chunk(envelope, &pool).await?
        } else {
            self.local
                .write_fragment(fragment_index, envelope, &pool)
                .await?;
            // EC fragment writes don't carry refcount semantics; report
            // stored=true so callers can count this as a successful ack.
            true
        };
        if let Some(m) = self.metrics.as_ref() {
            m.observe_put_recv("write_chunk", write_started.elapsed());
        }
        Ok(stored)
    }

    /// Shared handler for `GetFragment`: a fragment, or the whole copy
    /// ([`WHOLE_COPY`]).
    ///
    /// # Errors
    /// `ChunkError::NotFound` if no record. Adapter maps to wire status.
    pub(crate) async fn handle_get_fragment(
        &self,
        chunk_id: RustChunkId,
        fragment_index: u32,
        set: Option<FragmentSet>,
    ) -> Result<kiseki_crypto::envelope::Envelope, ChunkError> {
        if fragment_index == WHOLE_COPY {
            return self.local.read_chunk(&chunk_id, None).await;
        }
        self.local
            .read_fragment(&chunk_id, fragment_index, set)
            .await
    }

    /// Shared handler for `DeleteFragment`. Idempotent — deleting an
    /// absent fragment returns `Ok(false)` rather than `NotFound`.
    /// For the whole copy it decrements the chunk's refcount;
    /// reports `deleted=true` on a 0-transition.
    ///
    /// # Errors
    /// `ChunkError::Io` on backend failure.
    pub(crate) async fn handle_delete_fragment(
        &self,
        chunk_id: RustChunkId,
        fragment_index: u32,
    ) -> Result<bool, ChunkError> {
        if fragment_index == WHOLE_COPY {
            // `Ok(0)` (refcount hit zero, this was the last hold) and
            // `Err(NotFound)` (already gone) are NOT identical outcomes
            // even though both currently report `deleted=false` on
            // any-nonzero-refcount and any-NotFound — keep the arms
            // separate to make the semantics visible at the call site.
            match self.local.decrement_refcount(&chunk_id).await {
                Ok(0) => Ok(true),
                #[allow(clippy::match_same_arms)]
                Ok(_) => Ok(false),
                #[allow(clippy::match_same_arms)]
                Err(ChunkError::NotFound(_)) => Ok(false),
                Err(e) => Err(e),
            }
        } else {
            self.local.delete_fragment(&chunk_id, fragment_index).await
        }
    }

    /// Shared handler for `HasFragment`: the sets of which this node has the
    /// fragment.
    pub(crate) async fn handle_fragment_sets(
        &self,
        chunk_id: RustChunkId,
        fragment_index: u32,
    ) -> Vec<StoredSet> {
        self.local.fragment_sets(&chunk_id, fragment_index).await
    }

    /// Shared handler for `Reseal`.
    ///
    /// # Errors
    /// Of a [`ResealStep::Keep`]: the part may not be on the disk.
    pub(crate) async fn handle_reseal(&self, step: ResealStep) -> Result<Resealed, ChunkError> {
        let epoch = self.seals_under.as_ref().and_then(|says| says());
        crate::reseal::done_here(self.local.as_ref(), epoch, step).await
    }

    /// Wrap into a tonic server with the [`fabric_san_interceptor`]
    /// pre-applied. This is the production path: `ClusterChunkService`
    /// shares the data-path gRPC port with services like `LogService`
    /// that *do* accept tenant certs, so per-method gating on the
    /// fabric service is mandatory or a leaked tenant cert gains
    /// fragment access (Phase 16a I-Auth4 / I-T1).
    #[must_use]
    pub fn into_tonic_server_with_san_check(self) -> InterceptedClusterChunkService {
        // Configure size limits BEFORE wrapping with the interceptor —
        // tonic's `InterceptedService` doesn't expose
        // `max_decoding_message_size` on its outer wrapper.
        let server = ClusterChunkServiceServer::new(self)
            .max_decoding_message_size(crate::peer::FABRIC_MAX_MESSAGE_BYTES);
        tonic::service::interceptor::InterceptedService::new(server, fabric_san_interceptor)
    }
}

/// Concrete return type of [`ClusterChunkServer::into_tonic_server_with_san_check`].
/// The function-pointer-typed interceptor lets the runtime branch
/// between intercepted (mTLS, production) and non-intercepted
/// (plaintext development) builds at the same site without leaking a
/// generic interceptor type into the runtime crate.
pub type InterceptedClusterChunkService = tonic::service::interceptor::InterceptedService<
    ClusterChunkServiceServer<ClusterChunkServer>,
    fn(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status>,
>;

#[tonic::async_trait]
impl ClusterChunkService for ClusterChunkServer {
    async fn put_fragment(
        &self,
        request: Request<pb::PutFragmentRequest>,
    ) -> Result<Response<pb::PutFragmentResponse>, Status> {
        // Test-only slow-down knob. When the runtime atomic is set
        // (via admin POST `/admin/fabric/slow-ms/{ms}`), sleep that
        // many ms before accepting the fragment. Lets BDD scenarios
        // deterministically induce "Raft applies faster than fabric
        // acks" (the D-10 cross-stream ordering test in
        // `multi-node-raft.feature`) without fragile timing or
        // platform-specific iptables. Atomic so toggling is per-step.
        let slow_ms = FABRIC_SLOW_MS.load(std::sync::atomic::Ordering::Relaxed);
        if slow_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(slow_ms)).await;
        }
        // Test-only deny knob — when set, every `PutFragment` is
        // refused with `Unavailable` (mirroring "fabric port is
        // blocked but Raft is alive"). Lets BDD scenarios isolate
        // fabric-quorum failure from Raft-quorum failure (the D-5
        // 3-node Replication-3 scenario in `multi-node-raft.feature`).
        if FABRIC_DENY_INCOMING.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Status::unavailable(
                "fabric incoming disabled (test-only knob)",
            ));
        }
        // ADR-025 W4 — per-shard maintenance mode. When set,
        // reject writes with `FailedPrecondition` so operators can
        // drain the data path before reconfiguration. Reads are
        // unaffected (they walk the same `local` ops directly).
        if let Some((m, shard)) = self.maintenance.as_ref() {
            if m.is_in_maintenance(*shard) {
                return Err(Status::failed_precondition(
                    "shard is in maintenance mode (StorageAdminService.SetShardMaintenance)",
                ));
            }
        }
        let req = request.into_inner();
        let envelope = req
            .envelope
            .ok_or_else(|| Status::invalid_argument("envelope missing"))?;
        let decoding = std::time::Instant::now();
        let envelope = proto_envelope_to_rust(envelope)
            .map_err(|e| Status::invalid_argument(format!("bad envelope: {e}")))?;
        self.decoded(decoding);
        let pool = req
            .pool_id
            .as_ref()
            .map_or_else(|| self.default_pool.clone(), proto_pool_to_string);
        // Delegate to the shared handler — same logic the TCP-framed
        // adapter calls. Storage path is now transport-agnostic.
        let stored = self
            .handle_put_fragment(req.fragment_index, pool, envelope)
            .await
            .map_err(|e| chunk_err_to_status(&e))?;
        Ok(Response::new(pb::PutFragmentResponse { stored }))
    }

    async fn get_fragment(
        &self,
        request: Request<pb::GetFragmentRequest>,
    ) -> Result<Response<pb::GetFragmentResponse>, Status> {
        let req = request.into_inner();
        let chunk_id = proto_chunk_id_to_rust(req.chunk_id.as_ref())?;
        let set = match req.auth_tag {
            none if none.is_empty() => None,
            tag => Some(
                FragmentSet::try_from(tag)
                    .map_err(|_| Status::invalid_argument("auth_tag must be 16 bytes"))?,
            ),
        };
        let env = self
            .handle_get_fragment(chunk_id, req.fragment_index, set)
            .await
            .map_err(|e| chunk_err_to_status(&e))?;
        Ok(Response::new(pb::GetFragmentResponse {
            envelope: Some(rust_envelope_to_proto(&env)),
        }))
    }

    async fn delete_fragment(
        &self,
        request: Request<pb::DeleteFragmentRequest>,
    ) -> Result<Response<pb::DeleteFragmentResponse>, Status> {
        let req = request.into_inner();
        let chunk_id = proto_chunk_id_to_rust(req.chunk_id.as_ref())?;
        let deleted = self
            .handle_delete_fragment(chunk_id, req.fragment_index)
            .await
            .map_err(|e| chunk_err_to_status(&e))?;
        Ok(Response::new(pb::DeleteFragmentResponse { deleted }))
    }

    async fn has_fragment(
        &self,
        request: Request<pb::HasFragmentRequest>,
    ) -> Result<Response<pb::HasFragmentResponse>, Status> {
        let req = request.into_inner();
        let chunk_id = proto_chunk_id_to_rust(req.chunk_id.as_ref())?;
        let sets = self.handle_fragment_sets(chunk_id, req.fragment_index);
        let sets = sets.await;
        Ok(Response::new(pb::HasFragmentResponse {
            auth_tags: sets.iter().map(|s| s.set.to_vec()).collect(),
            epochs: sets.iter().map(|s| s.epoch).collect(),
            stored_age_ms: 0,
        }))
    }

    async fn reseal(
        &self,
        request: Request<pb::ResealRequest>,
    ) -> Result<Response<pb::ResealResponse>, Status> {
        use pb::reseal_request::Step;
        let bad = |why: &str| Status::invalid_argument(why);
        let step = request.into_inner().step;
        let step = match step.ok_or_else(|| bad("step missing"))? {
            Step::SealsUnder(_) => ResealStep::SealsUnder,
            Step::Keep(keep) => {
                let part = keep.part.ok_or_else(|| bad("part missing"))?;
                let pool = keep.pool_id.as_ref();
                ResealStep::Keep {
                    index: keep.fragment_index,
                    pool: pool.map_or_else(|| self.default_pool.clone(), proto_pool_to_string),
                    part: proto_envelope_to_rust(part)
                        .map_err(|e| bad(&format!("bad envelope: {e}")))?,
                    digest: <[u8; 32]>::try_from(keep.digest)
                        .map_err(|_| bad("digest must be 32 bytes"))?,
                }
            }
            Step::DropOlder(older) => ResealStep::DropOlder {
                chunk_id: proto_chunk_id_to_rust(older.chunk_id.as_ref())?,
                index: older.fragment_index,
                kept: FragmentSet::try_from(older.kept)
                    .map_err(|_| bad("kept must be 16 bytes"))?,
                up_to: older.up_to,
            },
        };
        let resealed = self.handle_reseal(step).await;
        let Resealed { done, epoch } = resealed.map_err(|e| chunk_err_to_status(&e))?;
        Ok(Response::new(pb::ResealResponse { done, epoch }))
    }
}

/// Tonic interceptor that enforces the `kiseki-fabric/<node-id>` SAN
/// role on every incoming request (D-1).
///
/// This relies on the TLS layer storing the peer cert chain in the
/// request extensions as `tonic::transport::server::TlsConnectInfo`.
/// The interceptor extracts the leaf cert DER and runs
/// [`verify_fabric_san`].
///
/// In step 7 the runtime wires this with `Server::tls_config(...)`
/// + `Router::add_service(server.with_interceptor(...))`.
pub fn fabric_san_interceptor(req: Request<()>) -> Result<Request<()>, Status> {
    let extensions = req.extensions();
    let info = extensions
        .get::<tonic::transport::server::TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>()
        .ok_or_else(|| Status::permission_denied("TLS client info missing — not on fabric port"))?;

    let certs = info
        .peer_certs()
        .ok_or_else(|| Status::permission_denied("client certificate required"))?;
    let leaf = certs
        .first()
        .ok_or_else(|| Status::permission_denied("client cert chain empty"))?;

    match verify_fabric_san(leaf.as_ref()) {
        Ok(_node_id) => Ok(req),
        Err(FabricAuthError::NotFabricRole | FabricAuthError::MissingSan) => {
            Err(Status::permission_denied("not a fabric-role certificate"))
        }
        Err(e) => Err(Status::permission_denied(format!(
            "fabric SAN check failed: {e}"
        ))),
    }
}

// -- proto ↔ rust converters --------------------------------------------------

fn proto_chunk_id_to_rust(p: Option<&pb::ChunkId>) -> Result<RustChunkId, Status> {
    let bytes = p
        .map(|c| c.value.as_slice())
        .ok_or_else(|| Status::invalid_argument("chunk_id missing"))?;
    if bytes.len() != 32 {
        return Err(Status::invalid_argument("chunk_id must be 32 bytes"));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(bytes);
    Ok(RustChunkId(arr))
}

fn proto_pool_to_string(p: &pb::AffinityPoolId) -> String {
    String::from_utf8_lossy(&p.value).into_owned()
}

#[derive(Debug, thiserror::Error)]
enum EnvelopeConvError {
    #[error("auth_tag must be 16 bytes")]
    BadAuthTag,
    #[error("nonce must be 12 bytes")]
    BadNonce,
    #[error("chunk_id must be 32 bytes")]
    BadChunkId,
    #[error("system_epoch missing")]
    MissingSystemEpoch,
    #[error("chunk_id missing")]
    MissingChunkId,
}

fn proto_envelope_to_rust(p: pb::Envelope) -> Result<RustEnvelope, EnvelopeConvError> {
    let mut auth_tag = [0u8; 16];
    if p.auth_tag.len() != 16 {
        return Err(EnvelopeConvError::BadAuthTag);
    }
    auth_tag.copy_from_slice(&p.auth_tag);

    let mut nonce = [0u8; 12];
    if p.nonce.len() != 12 {
        return Err(EnvelopeConvError::BadNonce);
    }
    nonce.copy_from_slice(&p.nonce);

    let chunk_id_proto = p.chunk_id.ok_or(EnvelopeConvError::MissingChunkId)?;
    if chunk_id_proto.value.len() != 32 {
        return Err(EnvelopeConvError::BadChunkId);
    }
    let mut cid = [0u8; 32];
    cid.copy_from_slice(&chunk_id_proto.value);

    let system_epoch = p
        .system_epoch
        .ok_or(EnvelopeConvError::MissingSystemEpoch)?;
    let tenant_epoch = p
        .tenant_epoch
        .map(|e| kiseki_common::tenancy::KeyEpoch(e.value));

    let tenant_wrapped_material = if p.tenant_wrapped_material.is_empty() {
        None
    } else {
        Some(p.tenant_wrapped_material)
    };

    Ok(RustEnvelope {
        ciphertext: p.ciphertext,
        auth_tag,
        nonce,
        system_epoch: kiseki_common::tenancy::KeyEpoch(system_epoch.value),
        tenant_epoch,
        tenant_wrapped_material,
        chunk_id: RustChunkId(cid),
    })
}

fn rust_envelope_to_proto(e: &RustEnvelope) -> pb::Envelope {
    pb::Envelope {
        ciphertext: e.ciphertext.clone(),
        auth_tag: e.auth_tag.to_vec(),
        nonce: e.nonce.to_vec(),
        // 16a only ships AES-256-GCM (matching kiseki-crypto). Use
        // the proto's AES_256_GCM enum value.
        algorithm: pb::EncryptionAlgorithm::Aes256Gcm as i32,
        system_epoch: Some(pb::KeyEpoch {
            value: e.system_epoch.0,
        }),
        tenant_epoch: e.tenant_epoch.map(|k| pb::KeyEpoch { value: k.0 }),
        tenant_wrapped_material: e.tenant_wrapped_material.clone().unwrap_or_default(),
        chunk_id: Some(pb::ChunkId {
            value: e.chunk_id.0.to_vec(),
        }),
    }
}

#[allow(dead_code)]
fn rust_org_to_proto(o: RustOrgId) -> pb::OrgId {
    pb::OrgId {
        value: o.0.to_string(),
    }
}

fn chunk_err_to_status(e: &ChunkError) -> Status {
    let msg = e.to_string();
    match e {
        ChunkError::NotFound(_) | ChunkError::SlabNotFound(_) => Status::not_found(msg),
        ChunkError::Corrupted(_) | ChunkError::DeviceUnavailable(_) | ChunkError::ChunkLost => {
            Status::data_loss(msg)
        }
        ChunkError::RetentionHoldActive(_) => Status::failed_precondition(msg),
        ChunkError::RefcountUnderflow(_)
        | ChunkError::EcInvalidConfig
        | ChunkError::EcEncodeFailed => Status::internal(msg),
        ChunkError::PoolFull(_) => Status::resource_exhausted(msg),
        ChunkError::Io(_) | ChunkError::Fjall(_) | ChunkError::QuorumLost { .. } => {
            Status::unavailable(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kiseki_chunk::pool::{AffinityPool, DeviceClass, DurabilityStrategy};
    use kiseki_chunk::store::ChunkStore;
    use kiseki_chunk::SyncBridge;
    use kiseki_common::ids::ChunkId;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_crypto::envelope::Envelope;

    use super::*;

    fn local_bridge(pool: &str) -> Arc<dyn AsyncChunkOps> {
        let store = ChunkStore::new();
        store.add_pool(AffinityPool {
            name: pool.to_owned(),
            device_class: DeviceClass::NvmeSsd,
            durability: DurabilityStrategy::Replication { copies: 1 },
            devices: vec![],
            capacity_bytes: 1 << 30,
            used_bytes: 0,
            requires_migration: false,
            ..Default::default()
        });
        Arc::new(SyncBridge::new(store))
    }

    fn make_envelope(seed: u8) -> Envelope {
        Envelope {
            chunk_id: ChunkId([seed; 32]),
            ciphertext: vec![seed; 64],
            auth_tag: [0u8; 16],
            nonce: [0u8; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        }
    }

    fn put_req(env: &Envelope, pool: &str) -> pb::PutFragmentRequest {
        pb::PutFragmentRequest {
            chunk_id: Some(pb::ChunkId {
                value: env.chunk_id.0.to_vec(),
            }),
            fragment_index: WHOLE_COPY,
            tenant_id: None,
            pool_id: Some(pb::AffinityPoolId {
                value: pool.as_bytes().to_vec(),
            }),
            envelope: Some(rust_envelope_to_proto(env)),
            leader_ts: None,
        }
    }

    #[tokio::test]
    async fn put_fragment_stores_envelope_in_local_store() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");
        let env = make_envelope(0xA1);
        let resp = server
            .put_fragment(Request::new(put_req(&env, "p")))
            .await
            .expect("put ok")
            .into_inner();
        assert!(resp.stored, "first put returns stored=true");
        // Second put on same chunk_id is a dedup hit → stored=false.
        let resp2 = server
            .put_fragment(Request::new(put_req(&env, "p")))
            .await
            .expect("put ok")
            .into_inner();
        assert!(!resp2.stored, "dedup put returns stored=false");
    }

    /// D28k: the node that wrote an EC chunk holds only a dataless dedup
    /// record for it. When a drain relocation (or repair) later puts
    /// fragment 0 there, the bytes must be stored and served back, not
    /// absorbed as a refcount bump with an empty envelope left to read.
    #[tokio::test]
    async fn fragment_zero_put_onto_an_ec_writer_record_is_served_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = kiseki_chunk::persistent_store::PersistentChunkStore::init(
            &dir.path().join("chunks.dev"),
            &dir.path().join("chunks.meta"),
            64 * 1024 * 1024,
        )
        .expect("init");
        let local: Arc<dyn AsyncChunkOps> = Arc::new(kiseki_chunk::SyncBridge::new(store));
        let env = make_envelope(0xC3);
        let marker = Envelope {
            ciphertext: Vec::new(),
            ..env.clone()
        };
        local
            .register_ec_chunk(&marker, "p")
            .await
            .expect("EC writer's dedup record");
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");
        server
            .put_fragment(Request::new(pb::PutFragmentRequest {
                fragment_index: 0,
                ..put_req(&env, "p")
            }))
            .await
            .expect("put");
        let got = server
            .get_fragment(Request::new(pb::GetFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: env.chunk_id.0.to_vec(),
                }),
                fragment_index: 0,
                auth_tag: Vec::new(),
            }))
            .await
            .expect("get ok")
            .into_inner()
            .envelope
            .expect("envelope present");
        assert_eq!(
            got.ciphertext, env.ciphertext,
            "fragment 0 must be served from the put, not the empty dedup record"
        );
    }

    /// D28k: `HasFragment(0)` on the EC writer's dataless dedup record is
    /// "absent"; after fragment 0 is put there it is "present"; a
    /// genuinely empty chunk (an empty file) is a whole copy.
    #[tokio::test]
    async fn has_fragment_zero_is_false_for_a_dataless_ec_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = kiseki_chunk::persistent_store::PersistentChunkStore::init(
            &dir.path().join("chunks.dev"),
            &dir.path().join("chunks.meta"),
            64 * 1024 * 1024,
        )
        .expect("init");
        let local: Arc<dyn AsyncChunkOps> = Arc::new(kiseki_chunk::SyncBridge::new(store));
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");

        let env = make_envelope(0xC4);
        let marker = Envelope {
            ciphertext: Vec::new(),
            ..env.clone()
        };
        // `register_ec_chunk` records the pre-EC length, as the EC write
        // path does, so the record is not mistaken for an empty chunk.
        let marker = Envelope {
            ciphertext: vec![0u8; env.ciphertext.len()],
            ..marker
        };
        local
            .register_ec_chunk(&marker, "p")
            .await
            .expect("EC writer's dedup record");
        assert!(
            server
                .handle_fragment_sets(env.chunk_id, 0)
                .await
                .is_empty(),
            "a dataless EC record was reported as holding fragment 0"
        );
        server
            .put_fragment(Request::new(pb::PutFragmentRequest {
                fragment_index: 0,
                ..put_req(&env, "p")
            }))
            .await
            .expect("put");
        let there = server.handle_fragment_sets(env.chunk_id, 0).await;
        assert_eq!(there, [StoredSet::of(&env)]);
        let whole = server.handle_fragment_sets(env.chunk_id, WHOLE_COPY).await;
        assert!(whole.is_empty(), "a fragment is not a whole copy");

        let empty = Envelope {
            ciphertext: Vec::new(),
            ..make_envelope(0xC5)
        };
        let empty_id = empty.chunk_id;
        local.write_chunk(empty, "p").await.expect("empty chunk");
        let whole = server.handle_fragment_sets(empty_id, WHOLE_COPY).await;
        assert!(
            !whole.is_empty(),
            "an empty file's chunk holds its fragment 0"
        );
    }

    #[tokio::test]
    async fn get_fragment_returns_stored_envelope() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");
        let env = make_envelope(0xB2);
        let chunk_id = env.chunk_id;

        server
            .put_fragment(Request::new(put_req(&env, "p")))
            .await
            .expect("put");

        let resp = server
            .get_fragment(Request::new(pb::GetFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: chunk_id.0.to_vec(),
                }),
                fragment_index: WHOLE_COPY,
                auth_tag: Vec::new(),
            }))
            .await
            .expect("get ok")
            .into_inner();
        let proto_env = resp.envelope.expect("envelope present");
        assert_eq!(proto_env.ciphertext, env.ciphertext);
        assert_eq!(proto_env.chunk_id.unwrap().value, chunk_id.0.to_vec());
    }

    #[tokio::test]
    async fn get_fragment_returns_not_found_for_absent_chunk() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(local, "p");
        let status = server
            .get_fragment(Request::new(pb::GetFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: vec![0u8; 32],
                }),
                fragment_index: WHOLE_COPY,
                auth_tag: Vec::new(),
            }))
            .await
            .expect_err("must fail");
        assert_eq!(status.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn delete_fragment_idempotent_on_absent_chunk() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(local, "p");
        let resp = server
            .delete_fragment(Request::new(pb::DeleteFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: vec![0u8; 32],
                }),
                fragment_index: WHOLE_COPY,
                tenant_id: None,
            }))
            .await
            .expect("delete must succeed even when absent")
            .into_inner();
        assert!(!resp.deleted, "absent chunk returns deleted=false");
    }

    #[tokio::test]
    async fn has_fragment_reports_presence_correctly() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");
        let env = make_envelope(0xC3);
        let chunk_id = env.chunk_id;

        // Before put: not present.
        let resp = server
            .has_fragment(Request::new(pb::HasFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: chunk_id.0.to_vec(),
                }),
                fragment_index: WHOLE_COPY,
            }))
            .await
            .expect("has ok")
            .into_inner();
        assert!(
            resp.auth_tags.is_empty(),
            "unstored fragment must report present=false"
        );

        // After put: present.
        server
            .put_fragment(Request::new(put_req(&env, "p")))
            .await
            .expect("put");
        let resp2 = server
            .has_fragment(Request::new(pb::HasFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: chunk_id.0.to_vec(),
                }),
                fragment_index: WHOLE_COPY,
            }))
            .await
            .expect("has ok")
            .into_inner();
        assert_eq!(
            resp2.auth_tags.len(),
            1,
            "stored fragment must report present=true"
        );
    }

    /// Phase 16d step 2: a fragment is stored via `write_fragment`, keyed
    /// by `(chunk_id, fragment_index)`.
    #[tokio::test]
    async fn put_fragment_at_nonzero_index_stores_via_write_fragment() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");

        // We can't put_req(env, p) directly here because the
        // make_envelope ciphertext is meant for the whole-envelope
        // path. For EC fragments the body is just shard bytes.
        let env = make_envelope(0xD4);
        let chunk_id = env.chunk_id;
        let mut req = put_req(&env, "p");
        req.fragment_index = 3;

        let resp = server
            .put_fragment(Request::new(req))
            .await
            .expect("16d accepts index>0")
            .into_inner();
        assert!(resp.stored, "fragment newly stored");

        // The fragment is queryable via list_fragments on the local
        // store.
        let frags = local.list_fragments(&chunk_id).await;
        assert_eq!(frags, vec![3], "fragment_index=3 stored locally");

        // The legacy `chunks` map is untouched.
        let local_count = kiseki_chunk::AsyncChunkOps::refcount(local.as_ref(), &chunk_id).await;
        assert!(
            matches!(local_count, Err(kiseki_chunk::ChunkError::NotFound(_))),
            "EC fragment must NOT bump the whole-envelope refcount",
        );
    }

    /// Phase 16d step 2: `get_fragment` on index>0 reads from the
    /// per-fragment store; index=0 keeps reading from the legacy
    /// `chunks` map.
    #[tokio::test]
    async fn get_fragment_at_nonzero_index_reads_via_read_fragment() {
        let local = local_bridge("p");
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");

        let env = make_envelope(0xE5);
        let chunk_id = env.chunk_id;
        let mut req = put_req(&env, "p");
        req.fragment_index = 2;
        server.put_fragment(Request::new(req)).await.expect("put");

        let resp = server
            .get_fragment(Request::new(pb::GetFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: chunk_id.0.to_vec(),
                }),
                fragment_index: 2,
                auth_tag: Vec::new(),
            }))
            .await
            .expect("get ok")
            .into_inner();
        let proto_env = resp.envelope.expect("envelope present");
        // The bytes returned ARE the shard body — for the test
        // envelope the shard body equals the input ciphertext.
        assert_eq!(proto_env.ciphertext, env.ciphertext);
    }

    /// The node that wrote an erasure-coded chunk has a record of it without
    /// data. If its fragment 0 cannot be read, that record is not the fragment.
    #[tokio::test]
    async fn a_broken_fragment_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let (device, meta) = (dir.path().join("dev"), dir.path().join("meta"));
        let store = kiseki_chunk::PersistentChunkStore::init(&device, &meta, 64 << 20).unwrap();
        let local: Arc<dyn AsyncChunkOps> = Arc::new(SyncBridge::new(store));
        let env = make_envelope(0xE6);
        local.register_ec_chunk(&env, "p").await.unwrap();
        local.write_fragment(0, env.clone(), "p").await.unwrap();
        let server = ClusterChunkServer::new(local, "p");
        let read = server
            .handle_get_fragment(env.chunk_id, 0, None)
            .await
            .unwrap();
        assert_eq!(read, env);

        let mut disk = std::fs::read(&device).unwrap();
        let sealed = &env.ciphertext;
        let at = disk.windows(sealed.len()).position(|w| w == &sealed[..]);
        disk[at.unwrap()] ^= 1;
        std::fs::write(&device, disk).unwrap();
        let read = server.handle_get_fragment(env.chunk_id, 0, None).await;
        assert!(matches!(read, Err(ChunkError::Io(_))), "{read:?}");
    }

    // In-process `FabricPeer` that records every put and serves
    // gets from its own map. Distinct from the lib.rs `MockPeer`
    // to keep the bug repro self-contained inside `server.rs`.
    struct TestPeer {
        name: &'static str,
        store: std::sync::Mutex<std::collections::HashMap<(ChunkId, u32), Envelope>>,
    }

    impl TestPeer {
        fn new(name: &'static str) -> Arc<Self> {
            Arc::new(Self {
                name,
                store: std::sync::Mutex::new(std::collections::HashMap::new()),
            })
        }
    }

    #[tonic::async_trait]
    impl crate::FabricPeer for TestPeer {
        fn name(&self) -> &str {
            self.name
        }
        async fn put_fragment(
            &self,
            chunk_id: ChunkId,
            fragment_index: u32,
            _tenant_id: kiseki_common::ids::OrgId,
            _pool_id: String,
            envelope: Envelope,
        ) -> Result<bool, crate::peer::FabricPeerError> {
            self.store
                .lock()
                .unwrap()
                .insert((chunk_id, fragment_index), envelope);
            Ok(true)
        }
        async fn get_fragment(
            &self,
            chunk_id: ChunkId,
            fragment_index: u32,
            _set: Option<FragmentSet>,
        ) -> Result<Envelope, crate::peer::FabricPeerError> {
            self.store
                .lock()
                .unwrap()
                .get(&(chunk_id, fragment_index))
                .cloned()
                .ok_or(crate::peer::FabricPeerError::NotFound)
        }
        async fn delete_fragment(
            &self,
            _chunk_id: ChunkId,
            _fragment_index: u32,
            _tenant_id: kiseki_common::ids::OrgId,
        ) -> Result<bool, crate::peer::FabricPeerError> {
            Ok(false)
        }
        async fn fragment_sets(
            &self,
            chunk_id: ChunkId,
            fragment_index: u32,
        ) -> Result<Vec<StoredSet>, crate::peer::FabricPeerError> {
            let store = self.store.lock().unwrap();
            let fragment = store.get(&(chunk_id, fragment_index));
            Ok(fragment.map(StoredSet::of).into_iter().collect())
        }
    }

    /// GCP 2026-05-02 regression: in a multi-node EC cluster the
    /// leader writes its own fragment locally via the chunk store, not
    /// through the server-side `put_fragment` RPC. The nonce, tag and
    /// epochs once were in a table that only the RPC filled, so a peer
    /// that asked the leader for its fragment got zeros, and AES-GCM
    /// verify failed for 1 of 6 readers. Now they are in the fragment's
    /// own record.
    ///
    /// This test drives the production-path APIs only: the
    /// leader's `ClusteredChunkStore::write_chunk` performs the real
    /// EC encode + local-fragment write, then a peer-side
    /// `ClusterChunkServer::get_fragment` (the real RPC handler) runs
    /// against the same local store.
    #[tokio::test]
    async fn leader_local_fragment_carries_crypto_through_get_fragment() {
        use kiseki_chunk::AsyncChunkOps;

        // 1. Shared local store — leader's client and leader's server
        //    both wrap it. In production they're separate Arcs onto
        //    the same `local_chunk_store` (see runtime.rs).
        let local = local_bridge("p");

        // 2. The leader's server.
        let server = ClusterChunkServer::new(Arc::clone(&local), "p");

        // 3. The leader's client (`ClusteredChunkStore`). Configured
        //    as `node-1` with one MockPeer (`node-2`) so EC 1+1
        //    placement spans exactly two slots. The MockPeer is the
        //    *receiver* of the leader's fan-out write — it has no
        //    role in this test's read assertion.
        let p2 = TestPeer::new("node-2");
        let cfg = crate::ClusterCfg::new(kiseki_common::ids::OrgId(uuid::Uuid::nil()), "p")
            .with_min_acks(1)
            .with_self_node_id(1)
            .with_cluster_nodes(vec![1, 2])
            .with_ec_strategy(crate::ec::EcStrategy::Ec { data: 1, parity: 1 });
        let client = crate::ClusteredChunkStore::new(
            Arc::clone(&local),
            vec![Arc::clone(&p2) as Arc<dyn crate::FabricPeer>],
            cfg,
        );

        // 4. A real envelope with non-zero crypto. AES-GCM auth_tag is
        //    16 bytes, nonce is 12 bytes; both must survive the
        //    leader-local-write → peer-get_fragment round-trip.
        let chunk_id = ChunkId([0xF1; 32]);
        let envelope = Envelope {
            chunk_id,
            ciphertext: (0u8..64).collect(),
            auth_tag: [0xAAu8; 16],
            nonce: [0xBBu8; 12],
            system_epoch: KeyEpoch(7),
            tenant_epoch: Some(KeyEpoch(3)),
            tenant_wrapped_material: Some(b"wrapped-key-bytes".to_vec()),
        };

        // 5. Production write path. write_chunk → write_chunk_ec →
        //    for placement[i] == self_node_id, calls
        //    `local.write_fragment`; for the
        //    other slot, fans out to `p2`.
        client
            .write_chunk(envelope.clone(), "p")
            .await
            .expect("leader write_chunk must succeed");

        // 6. Discover which fragment_index the leader holds locally.
        //    Use the same placement function the client used.
        let placement = crate::placement::pick_placement(&chunk_id, &[1u64, 2u64], 2);
        let leader_idx = placement
            .iter()
            .position(|&n| n == 1)
            .map(|i| u32::try_from(i).unwrap())
            .expect("leader (node 1) is in placement");
        // Sanity: local store actually has that fragment.
        let stored_indices = local.list_fragments(&chunk_id).await;
        assert!(
            stored_indices.contains(&leader_idx),
            "leader wrote fragment {leader_idx} locally; have {stored_indices:?}",
        );

        // 7. Production read path: simulate a peer's fabric client
        //    asking the leader's server for the leader's local
        //    fragment.
        let resp = server
            .get_fragment(Request::new(pb::GetFragmentRequest {
                chunk_id: Some(pb::ChunkId {
                    value: chunk_id.0.to_vec(),
                }),
                fragment_index: leader_idx,
                auth_tag: Vec::new(),
            }))
            .await
            .expect("get_fragment must succeed")
            .into_inner();
        let proto_env = resp.envelope.expect("envelope present");

        // 8. The crypto must round-trip.
        assert_eq!(
            proto_env.auth_tag.as_slice(),
            envelope.auth_tag.as_slice(),
            "auth_tag must round-trip via leader's local-write path",
        );
        assert_eq!(
            proto_env.nonce.as_slice(),
            envelope.nonce.as_slice(),
            "nonce must round-trip — a zero nonce on the reader makes \
             AES-GCM verify fail with `AEAD authentication failed`",
        );
        assert_eq!(
            proto_env.system_epoch.map(|e| e.value),
            Some(envelope.system_epoch.0),
            "system_epoch must round-trip",
        );
        assert_eq!(
            proto_env.tenant_epoch.map(|e| e.value),
            envelope.tenant_epoch.map(|e| e.0),
            "tenant_epoch must round-trip",
        );
        assert_eq!(
            proto_env.tenant_wrapped_material,
            envelope.tenant_wrapped_material.clone().unwrap_or_default(),
            "tenant_wrapped_material must round-trip",
        );
    }
}
