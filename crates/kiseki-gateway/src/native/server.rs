//! `ServerImpl` — binding-agnostic native gateway data-service handler.
//!
//! ADR-042 §1.8: every binding (gRPC, TCP-framed-postcard, ibverbs,
//! libfabric/cxi) ships its own adapter that decodes its
//! binding-specific request shape and dispatches into the inherent
//! methods on this struct, passing `&dyn RequestPrincipal` for the
//! per-request identity context. Behavioral logic (commit-on-close,
//! dedup, name binding, lease semantics) lives in [`GatewayOps`];
//! this module is the proto-decode + status-mapping shim plus
//! per-call audit emission.
//!
//! Per ADR-042 §1.8 enforcement (Makefile arch-check rule): this
//! module MUST NOT reference binding-specific request-metadata types
//! (`tonic::Request`, `tonic::Response`, `tonic::Streaming`,
//! TCP-framed `ConnectionContext`, cxi `AttestationContext`). The
//! `grpc` and `tcp_framed` adapters live in sibling modules and own
//! the wire decode.
//!
//! The POSIX verbs are in the module [`super::posix`].

#![allow(clippy::too_many_lines)]
// Native data-service handlers share the binding-agnostic `async fn`
// shape so adapters (gRPC, TCP-framed, ibverbs, libfabric) can
// `.await` them uniformly. A few handlers are placeholders that
// don't yet exercise gateway-side awaits (Phase 2/4 inode work);
// they stay async to preserve the wire-shape contract.
#![allow(clippy::unused_async)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use kiseki_audit::{audit_text, AuditText, Principal, Reported};
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_proto::v1::native as np;
use tonic::Status;

use crate::error::GatewayError;
use crate::mem_gateway::gateway_read_retry_budget;
use crate::ops::{
    GatewayOps, ListedPart, ReadRequest, Upload, WriteConditional, WriteRequest, WriteSurface,
};

use super::lease_store::{AcquireOutcome, LeaseStore, ReleaseOutcome, RenewOutcome};
use super::proxy_client::ProxyClient;
use super::signing_keys::SigningKeys;

/// Maximum bytes per `BatchFetchDek` request (gate-1 round-2 N2).
const MAX_BATCH_DEK_TICKETS: usize = 1024;

/// Gateway-side native gRPC handler.
///
/// Wraps a [`GatewayOps`] and several pieces of native-only state:
/// signing keys, lease store, topology snapshot (live `AtomicU64` for
/// the current version + a snapshot of nodes + shards-per-tenant). All
/// fields are `Arc` so the handler can be cheaply cloned per RPC.
pub struct ServerImpl {
    ops: Arc<dyn GatewayOps>,
    signing_keys: Arc<SigningKeys>,
    lease_store: Arc<LeaseStore>,
    topology: Arc<TopologyInjector>,
    /// In-flight streaming writes per tenant (I-NG11), keyed by the
    /// caller's SAN tenant segment: the cap is checked when a stream
    /// opens, before its header (and so its payload tenant) has arrived.
    /// Enforced here by [`Self::admit_stream`] (Phase 18g B6); the
    /// client-side `StreamSlot` is only an early reject.
    stream_caps: Arc<parking_lot::Mutex<std::collections::HashMap<String, u64>>>,
    max_streams_per_tenant: u64,
    /// `kiseki_native_stream_cap_rejected_total`: streams refused at the
    /// cap (Phase 18g). `None` in tests that do not wire metrics.
    stream_cap_rejected: Option<prometheus::IntCounter>,
    /// I-NG19 / ADR-042 §12: tenants whose `workflow_ref_required_for_writes`
    /// is set. Empty in production until the tenant store carries the
    /// field (owed, D34a); every tenant then has the default policy.
    workflow_ref_required: std::collections::HashSet<OrgId>,
    /// `kiseki_native_writes_unattributed_total{tenant}` (ADR-042 §12).
    unattributed_writes: Option<prometheus::IntCounterVec>,
    /// ADR-042 §4 proxy fallback toggle — `KISEKI_NATIVE_PROXY_FALLBACK`.
    /// `true` by default (flipped 2026-05-20 per GH #97 — single-
    /// endpoint native/FUSE/NFS clients against multi-shard topology
    /// are unusable otherwise, since ~(N-1)/N of writes hit a
    /// non-local-leader shard and 5xx with `LeaderUnavailable`).
    /// Operators that want ADR-042 §4's original "explicit-routing-
    /// only" semantics set `KISEKI_NATIVE_PROXY_FALLBACK=off`. When
    /// on, per-verb proxy code paths catch
    /// [`GatewayError::ForwardToLeader`] and dial the leader via
    /// [`proxy_client`].
    proxy_fallback_enabled: AtomicBool,
    /// ADR-042 §4 proxy channel pool. `None` when proxy fallback is
    /// off or hasn't been wired; the per-verb proxy paths fall back
    /// to surfacing the original `ForwardToLeader` error in that case.
    proxy_client: Option<Arc<ProxyClient>>,
    /// I-NG23: lease grants and releases are recorded here. `None` in
    /// tests that do not care; the runtime always wires the cluster log.
    audit: Option<Arc<dyn kiseki_audit::AuditOps + Send + Sync>>,
    /// What the POSIX verbs work on, shared with the NFS server.
    files: Arc<super::posix::FilesOf>,
}

/// Topology snapshot (server side). The data-path runtime updates this
/// whenever shard leadership / namespace placement changes; the handler
/// reads it on every `GetTopology` and on every response to inject the
/// `kiseki-topology-version` trailer.
pub struct TopologyInjector {
    /// Monotonic counter — bumped on any topology change.
    pub version: AtomicU64,
    /// Latest snapshot. `parking_lot::RwLock` so the read path is
    /// lock-free under contention.
    pub snapshot: parking_lot::RwLock<TopologySnapshot>,
}

/// What `GetTopology` returns. Owns the per-tenant filtering — see
/// `ServerImpl::filtered_topology_for`.
#[allow(missing_docs)]
#[derive(Clone, Default)]
pub struct TopologySnapshot {
    pub nodes: Vec<np::NodeInfo>,
    /// Per-tenant shard list (F-H3 fix).
    pub shards_by_tenant: std::collections::HashMap<OrgId, Vec<np::ShardLeadership>>,
}

impl TopologyInjector {
    /// Empty initial topology with version 0.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            version: AtomicU64::new(0),
            snapshot: parking_lot::RwLock::new(TopologySnapshot::default()),
        }
    }

    /// Bump the version counter and replace the snapshot. Caller is
    /// responsible for emitting the new version on every subsequent
    /// response.
    pub fn replace(&self, snap: TopologySnapshot) {
        *self.snapshot.write() = snap;
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

impl ServerImpl {
    /// Build a new handler with sensible defaults
    /// (`max_streams_per_tenant = 256`, proxy fallback ON per GH #97).
    #[must_use]
    pub fn new(ops: Arc<dyn GatewayOps>, signing_keys: Arc<SigningKeys>) -> Self {
        Self {
            ops,
            signing_keys,
            lease_store: Arc::new(LeaseStore::new(60_000)),
            topology: Arc::new(TopologyInjector::empty()),
            stream_caps: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            max_streams_per_tenant: 256,
            stream_cap_rejected: None,
            workflow_ref_required: std::collections::HashSet::new(),
            unattributed_writes: None,
            proxy_fallback_enabled: AtomicBool::new(true),
            proxy_client: None,
            audit: None,
            files: Arc::default(),
        }
    }

    /// I-NG23: record lease grants and releases in `audit`.
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// The same server with no audit store, sharing its lease table.
    #[cfg(test)]
    fn with_audit_cleared(mut self) -> Self {
        self.audit = None;
        self
    }

    /// I-NG23: commit a `NativeLease` record on the tenant's shard,
    /// attributed to the canonical SAN principal; the store fills the
    /// timestamp. Route (a) (`theorem.md` §4 (A); D29d(d)):
    /// The request record goes through here *before* the lease table
    /// changes, and the handler fails `UNAVAILABLE` on `Err`.
    async fn audit_lease(
        &self,
        tenant: OrgId,
        principal: &str,
        description: AuditText,
    ) -> Result<(), Status> {
        let Some(audit) = self.audit.as_ref() else {
            return Ok(());
        };
        audit
            .append_committed(Self::lease_event(tenant, principal, description))
            .await
            .map_err(|e| Status::unavailable(format!("audit log: {e}; lease not changed")))
    }

    /// I-NG7 / I-T1: a certificate whose tenant differs from the payload's
    /// is refused, and the refusal is recorded (adversary 2026-12-19: it
    /// was refused silently, so a cross-tenant probe left no trace). The
    /// record is system-scoped: the probed tenant's own trail is owed
    /// (D31b). A refusal has no effect to withhold, so a failed append is
    /// logged and the request is refused either way.
    ///
    /// Who asks is what the certificate says: a tenant, and nobody in it until
    /// a request can show an identity (ADR-059 D3).
    pub(super) async fn requester(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        payload_tenant: OrgId,
    ) -> Result<Requester, Status> {
        self.enforce_tenant(principal, payload_tenant).await?;
        Ok(Requester::unidentified(payload_tenant))
    }

    /// [`Self::requester`] for a call that does not say yet who asks. What it needs
    /// (ADR-059 D6) comes with the decision.
    async fn enforce_tenant(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        payload_tenant: OrgId,
    ) -> Result<(), Status> {
        let Err(refusal) = enforce_san_payload_tenant_match(principal, &payload_tenant) else {
            return Ok(());
        };
        if let Some(audit) = self.audit.as_ref() {
            let mut event = Self::lease_event(
                payload_tenant,
                principal.cert_san_canonical(),
                audit_text!["native request refused: ", Reported(refusal.message())],
            );
            event.event_type = kiseki_audit::event::AuditEventType::AuthFailure;
            event.tenant_id = None;
            if let Err(e) = audit.append_committed(event).await {
                tracing::warn!(error = %e, "audit: cross-tenant refusal record failed");
            }
        }
        Err(refusal)
    }

    /// The outcome record after the lease table changed. A failure is
    /// logged, not returned: the change has happened.
    async fn audit_lease_outcome(&self, tenant: OrgId, principal: &str, description: AuditText) {
        if let Err(e) = self.audit_lease(tenant, principal, description).await {
            tracing::warn!(error = %e, "audit: lease outcome record failed");
        }
    }

    fn lease_event(
        tenant: OrgId,
        principal: &str,
        description: AuditText,
    ) -> kiseki_audit::event::AuditEvent {
        kiseki_audit::event::AuditEvent {
            sequence: kiseki_common::ids::SequenceNumber(0),
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 0,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(0),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 0,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            event_type: kiseki_audit::event::AuditEventType::NativeLease,
            tenant_id: Some(tenant),
            actor: audit_text![Principal(principal)],
            description,
            origin_node: None,
        }
    }

    /// ADR-042 §4 — flip the proxy fallback on/off. Runtime calls this
    /// at startup based on `KISEKI_NATIVE_PROXY_FALLBACK`. The flag
    /// can also be toggled at runtime (e.g., from a future admin
    /// gRPC) since it's an `AtomicBool`.
    pub fn set_proxy_fallback_enabled(&self, enabled: bool) {
        self.proxy_fallback_enabled.store(enabled, Ordering::SeqCst);
    }

    /// Read the current proxy fallback toggle.
    #[must_use]
    pub fn is_proxy_fallback_enabled(&self) -> bool {
        self.proxy_fallback_enabled.load(Ordering::SeqCst)
    }

    /// ADR-042 §4 — wire the proxy channel pool. Once set, per-verb
    /// proxy paths use this to dial peer leaders. Setting to `None`
    /// disables proxying (the flag alone is not enough — the
    /// channel pool must be present too).
    #[must_use]
    pub fn with_proxy_client(mut self, pc: Arc<ProxyClient>) -> Self {
        self.proxy_client = Some(pc);
        self
    }

    /// Borrow the proxy channel pool (if any). Tests + runtime
    /// inspection.
    #[must_use]
    pub fn proxy_client(&self) -> Option<&Arc<ProxyClient>> {
        self.proxy_client.as_ref()
    }

    /// Admit one streaming write for `principal`'s tenant, or refuse it
    /// with `ResourceExhausted{native_concurrent_stream_cap}` (I-NG11).
    /// Called by every streaming write handler before it allocates a
    /// staging buffer. The check and the increment happen under one
    /// lock, so concurrent opens cannot both take the last slot. The
    /// returned guard releases the slot when the stream ends, however it
    /// ends. The decision is the verified `stream_open_admitted`, so a
    /// cap of 0 admits nothing, as the frozen spec requires.
    ///
    /// # Errors
    /// `ResourceExhausted` when the tenant already has the cap's number
    /// of streams in flight.
    #[allow(clippy::result_large_err)]
    pub fn admit_stream(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
    ) -> Result<StreamGuard, Status> {
        let key = principal
            .cert_san_canonical()
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_owned();
        let mut caps = self.stream_caps.lock();
        let active = caps.entry(key.clone()).or_insert(0);
        if !kiseki_proto::native_gateway_kernel::stream_open_admitted(
            *active,
            self.max_streams_per_tenant,
        ) {
            if *active == 0 {
                caps.remove(&key);
            }
            if let Some(c) = &self.stream_cap_rejected {
                c.inc();
            }
            return Err(Status::resource_exhausted(format!(
                "native_concurrent_stream_cap: {} streams in flight for this tenant",
                self.max_streams_per_tenant
            )));
        }
        *active += 1;
        Ok(StreamGuard {
            caps: Arc::clone(&self.stream_caps),
            key,
        })
    }

    /// I-NG7: [`Self::admit_stream`], with a refusal recorded as a
    /// security failure at the proto-handler boundary. The record is
    /// system-scoped: the stream is refused before its header names a
    /// tenant. A refusal has no effect to withhold, so a failed append is
    /// logged and the stream is refused either way.
    ///
    /// # Errors
    /// `ResourceExhausted` when the tenant's stream cap is reached.
    pub async fn admit_stream_audited(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
    ) -> Result<StreamGuard, Status> {
        let refusal = match self.admit_stream(principal) {
            Ok(guard) => return Ok(guard),
            Err(refusal) => refusal,
        };
        if let Some(audit) = self.audit.as_ref() {
            let mut event = Self::lease_event(
                OrgId(uuid::Uuid::nil()),
                principal.cert_san_canonical(),
                audit_text!["native stream refused: ", Reported(refusal.message())],
            );
            event.event_type = kiseki_audit::event::AuditEventType::AuthFailure;
            event.tenant_id = None;
            if let Err(e) = audit.append_committed(event).await {
                tracing::warn!(error = %e, "audit: stream-cap refusal record failed");
            }
        }
        Err(refusal)
    }

    /// Override the per-tenant in-flight stream cap.
    #[must_use]
    pub fn with_max_streams_per_tenant(mut self, cap: u64) -> Self {
        self.max_streams_per_tenant = cap;
        self
    }

    /// I-NG19: the tenants that require `workflow_ref` on writes.
    #[must_use]
    pub fn with_workflow_ref_required(mut self, tenants: std::collections::HashSet<OrgId>) -> Self {
        self.workflow_ref_required = tenants;
        self
    }

    /// Count writes accepted without `workflow_ref`
    /// (`kiseki_native_writes_unattributed_total{tenant}`).
    #[must_use]
    pub fn with_unattributed_writes_counter(mut self, counter: prometheus::IntCounterVec) -> Self {
        self.unattributed_writes = Some(counter);
        self
    }

    /// I-NG19 / ADR-042 §12, at the proto-handler boundary and before
    /// any storage work: a tenant that requires `workflow_ref` has a
    /// write without one refused, with a security-failure record.
    /// `Ok(true)` means the default policy admitted an unattributed
    /// write: the caller counts it with [`Self::count_unattributed`] once
    /// the write has succeeded (adversary F2: counting before the write
    /// counted failed attempts).
    pub(super) async fn apply_workflow_ref_policy(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        tenant: OrgId,
        present: bool,
    ) -> Result<bool, Status> {
        match kiseki_proto::native_gateway_kernel::workflow_ref_write_policy_outcome(
            present,
            self.workflow_ref_required.contains(&tenant),
        ) {
            2 => {
                let refusal = Status::invalid_argument(
                    "workflow_ref_required: this tenant requires workflow_ref on writes",
                );
                if let Some(audit) = self.audit.as_ref() {
                    let mut event = Self::lease_event(
                        tenant,
                        principal.cert_san_canonical(),
                        audit_text!["native write refused: ", Reported(refusal.message())],
                    );
                    event.event_type = kiseki_audit::event::AuditEventType::AuthFailure;
                    // A refusal has no effect to withhold; a failed
                    // append is logged and the write is refused either way.
                    if let Err(e) = audit.append_committed(event).await {
                        tracing::warn!(error = %e, "audit: workflow_ref refusal record failed");
                    }
                }
                Err(refusal)
            }
            1 => Ok(true),
            0 => Ok(false),
            // The kernel returns 0, 1 or 2; anything else fails closed
            // (adversary F6).
            other => Err(Status::internal(format!(
                "workflow_ref policy: unknown outcome {other}"
            ))),
        }
    }

    /// Count an accepted unattributed write
    /// (`kiseki_native_writes_unattributed_total{tenant}`). A request a
    /// peer proxied here (`forwarded_from_node` set) was counted at its
    /// origin, so it is not counted again (adversary F3).
    pub(super) fn count_unattributed(
        &self,
        unattributed: bool,
        cf: &np::ControlFields,
        tenant: OrgId,
    ) {
        if !unattributed || cf.forwarded_from_node.is_some() {
            return;
        }
        if let Some(c) = &self.unattributed_writes {
            c.with_label_values(&[tenant.0.to_string().as_str()]).inc();
        }
    }

    /// ADR-042 §11.1 / gate-1 N4: wrap the gateway's upload id in the
    /// HMAC-signed, tenant-bound envelope (`multipart_upload_id`),
    /// base64url without padding on the wire.
    fn sign_upload_id(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        raw: &str,
    ) -> Result<String, Status> {
        use base64::Engine as _;
        let handle = uuid::Uuid::parse_str(raw)
            .map_err(|e| Status::internal(format!("gateway upload id is not a UUID: {e}")))?;
        let sign = || {
            let inner = super::multipart_upload_id::MultipartUploadIdInner {
                schema_version: 1,
                tenant_id: tenant,
                namespace_id: namespace,
                internal_handle: *handle.as_bytes(),
                issued_at_millis_since_epoch: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                master_key_epoch: self.signing_keys.current_epoch(),
            };
            super::multipart_upload_id::serialize_signed(&self.signing_keys, &inner)
        };
        // A rotation between reading the current epoch and signing can
        // retire that epoch at once under a zero grace window; one retry
        // picks up the new current epoch (adversary F4).
        let bytes = sign()
            .or_else(|_| sign())
            .map_err(|e| Status::internal(format!("upload_id signing: {e}")))?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }

    /// Verify a wire `upload_id` against the caller's (already
    /// SAN-checked) tenant and return the upload it names. A forged,
    /// unsigned or other-tenant id is `PermissionDenied` with one opaque
    /// message (the reason goes to the log, not the caller), and the
    /// refusal is recorded (I-NG7: proto-boundary rejections emit a
    /// security-failure event).
    async fn open_upload_id(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        wire: &str,
        who: &Requester,
    ) -> Result<Upload, Status> {
        use base64::Engine as _;
        let verified = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(wire)
            .map_err(|_| "not a signed upload id".to_owned())
            .and_then(|bytes| {
                super::multipart_upload_id::verify_and_decode(
                    &self.signing_keys,
                    &bytes,
                    &who.tenant(),
                )
                .map_err(|e| match e {
                    // Not a forgery: the id was minted under a key epoch
                    // whose rotation grace has passed (adversary F2).
                    super::multipart_upload_id::MultipartUploadIdError::KeyEpochUnknown(_) => {
                        "stale key epoch".to_owned()
                    }
                    other => other.to_string(),
                })
            });
        match verified {
            Ok(inner) => Ok(Upload {
                // The id is of this tenant, as was just checked.
                who: who.clone(),
                namespace_id: inner.namespace_id,
                id: uuid::Uuid::from_bytes(inner.internal_handle).to_string(),
                // The client does not say it again.
                name: None,
            }),
            Err(why) => {
                tracing::warn!(reason = %why, "native multipart: upload_id refused");
                if let Some(audit) = self.audit.as_ref() {
                    let mut event = Self::lease_event(
                        who.tenant(),
                        principal.cert_san_canonical(),
                        if why == "stale key epoch" {
                            "native multipart refused: upload_id key epoch past rotation grace"
                                .into()
                        } else {
                            "native multipart refused: upload_id not issued to this tenant".into()
                        },
                    );
                    event.event_type = kiseki_audit::event::AuditEventType::AuthFailure;
                    if let Err(e) = audit.append_committed(event).await {
                        tracing::warn!(error = %e, "audit: upload_id refusal record failed");
                    }
                }
                Err(Status::permission_denied("upload_id refused"))
            }
        }
    }

    /// Count streams refused at the cap
    /// (`kiseki_native_stream_cap_rejected_total`).
    #[must_use]
    pub fn with_stream_cap_rejected_counter(mut self, counter: prometheus::IntCounter) -> Self {
        self.stream_cap_rejected = Some(counter);
        self
    }

    /// Inject a live [`TopologyInjector`] (the same one the runtime
    /// updates on shard-leader / placement changes).
    #[must_use]
    pub fn with_topology(mut self, t: Arc<TopologyInjector>) -> Self {
        self.topology = t;
        self
    }

    /// Override the lease store (tests).
    #[must_use]
    pub fn with_lease_store(mut self, ls: Arc<LeaseStore>) -> Self {
        self.lease_store = ls;
        self
    }

    /// Borrow the underlying `GatewayOps`. Used by tests.
    #[must_use]
    pub fn ops(&self) -> &Arc<dyn GatewayOps> {
        &self.ops
    }

    /// The file layers that the POSIX verbs work on.
    #[must_use]
    pub fn files(&self) -> &Arc<super::posix::FilesOf> {
        &self.files
    }

    /// Borrow the signing-key store. Used by tests.
    #[must_use]
    pub fn signing_keys(&self) -> &Arc<SigningKeys> {
        &self.signing_keys
    }

    /// Borrow the lease store. Used by tests.
    #[must_use]
    pub fn lease_store(&self) -> &Arc<LeaseStore> {
        &self.lease_store
    }

    /// Borrow the topology injector. Used by tests / runtime.
    #[must_use]
    pub fn topology(&self) -> &Arc<TopologyInjector> {
        &self.topology
    }
}

// ---------------------------------------------------------------------
// Helpers — proto <-> domain
// ---------------------------------------------------------------------

#[allow(clippy::result_large_err, clippy::ref_option)]
fn require_control(c: &Option<np::ControlFields>) -> Result<&np::ControlFields, Status> {
    c.as_ref()
        .ok_or_else(|| Status::invalid_argument("control fields required"))
}

#[allow(clippy::result_large_err)]
pub(super) fn validate_idempotency_key(key: &[u8]) -> Result<(), Status> {
    if !kiseki_common::spiffe_san_kernel::idempotency_key_len_valid(key.len() as u64) {
        return Err(Status::invalid_argument(
            "idempotency_key must be 1..=64 bytes",
        ));
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
pub(super) fn org_from_proto(o: Option<&kiseki_proto::v1::OrgId>) -> Result<OrgId, Status> {
    let s = o.ok_or_else(|| Status::invalid_argument("tenant_id required"))?;
    let uuid = uuid::Uuid::parse_str(&s.value)
        .map_err(|e| Status::invalid_argument(format!("tenant_id: {e}")))?;
    Ok(OrgId(uuid))
}

/// Cross-check the payload `tenant_id` against the canonical SAN URI
/// surfaced via [`RequestPrincipal::cert_san_canonical`] (ADR-042
/// §1.8). Gate-1 F-H1 — second half: the proto handler is responsible
/// for the SAN ↔ payload binding; bindings stash the canonical SAN at
/// connection-acceptance time and the principal-adapter exposes it.
///
/// The canonical SAN URI carries the tenant id as the trailing
/// `/<tenant_id>` path segment. We require byte-equality between
/// that segment and the payload's UUID-stringified `OrgId` value.
///
/// In plaintext development mode the gRPC interceptor installs a
/// synthetic `dev` SAN; the cross-check is then a no-op (production
/// runtimes flip `require_tls = true` and the dev SAN never appears).
///
/// The principal is `&dyn RequestPrincipal` so this function is
/// binding-agnostic — TCP-framed, ibverbs, libfabric/cxi all reach
/// the same check via their own adapter that fills in the canonical
/// SAN from their per-connection stash.
#[allow(clippy::result_large_err)]
/// One admitted streaming write (I-NG11). Dropping it releases the slot.
#[derive(Debug)]
pub struct StreamGuard {
    caps: Arc<parking_lot::Mutex<std::collections::HashMap<String, u64>>>,
    key: String,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let mut caps = self.caps.lock();
        if let Some(active) = caps.get_mut(&self.key) {
            *active = active.saturating_sub(1);
            if *active == 0 {
                caps.remove(&self.key);
            }
        }
    }
}

fn enforce_san_payload_tenant_match(
    principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
    payload_tenant: &OrgId,
) -> Result<(), Status> {
    let san = principal.cert_san_canonical();
    if san.is_empty() {
        // Adapter present but no canonical SAN was stashed (interceptor
        // not installed — e.g. unit tests on the bare ServerImpl).
        // Skip the check rather than fail-closed; the test harness is
        // responsible for installing a real or synthetic SAN when
        // behavior depends on it.
        return Ok(());
    }
    // The canonical SAN format is `spiffe://kiseki/tenant/<tenant_id>`
    // (per `CanonicalSanUri`); pull the trailing segment.
    let tenant = san.rsplit('/').next().unwrap_or("");
    if tenant == "dev" {
        // Plaintext development principal — single-tenant posture.
        return Ok(());
    }
    let payload_str = payload_tenant.0.to_string();
    if tenant == payload_str {
        return Ok(());
    }
    Err(Status::permission_denied(format!(
        "san_payload_tenant_mismatch: cert SAN tenant {tenant:?} != payload tenant {payload_str:?}",
    )))
}

#[allow(clippy::result_large_err)]
pub(super) fn ns_from_proto(
    o: Option<&kiseki_proto::v1::NamespaceId>,
) -> Result<NamespaceId, Status> {
    let s = o.ok_or_else(|| Status::invalid_argument("namespace_id required"))?;
    let uuid = uuid::Uuid::parse_str(&s.value)
        .map_err(|e| Status::invalid_argument(format!("namespace_id: {e}")))?;
    Ok(NamespaceId(uuid))
}

#[allow(clippy::result_large_err)]
fn comp_from_proto(o: Option<&kiseki_proto::v1::CompositionId>) -> Result<CompositionId, Status> {
    let s = o.ok_or_else(|| Status::invalid_argument("composition_id required"))?;
    let uuid = uuid::Uuid::parse_str(&s.value)
        .map_err(|e| Status::invalid_argument(format!("composition_id: {e}")))?;
    Ok(CompositionId(uuid))
}

fn org_to_proto(o: OrgId) -> kiseki_proto::v1::OrgId {
    kiseki_proto::v1::OrgId {
        value: o.0.to_string(),
    }
}

fn ns_to_proto(n: NamespaceId) -> kiseki_proto::v1::NamespaceId {
    kiseki_proto::v1::NamespaceId {
        value: n.0.to_string(),
    }
}

fn comp_to_proto(c: CompositionId) -> kiseki_proto::v1::CompositionId {
    kiseki_proto::v1::CompositionId {
        value: c.0.to_string(),
    }
}

fn etag_for(c: CompositionId) -> np::Etag {
    // ETag is the composition UUID bytes (16 bytes). Stable for the
    // lifetime of the composition; deterministic across nodes.
    np::Etag {
        value: c.0.as_bytes().to_vec(),
    }
}

/// The status that a gRPC surface answers for a refusal.
#[must_use]
pub fn map_gateway_error(e: GatewayError) -> Status {
    match e {
        GatewayError::AuthenticationFailed(m) => Status::unauthenticated(m),
        GatewayError::OperationNotSupported(m) => Status::unimplemented(m),
        GatewayError::ProtocolError(m) | GatewayError::InvalidArgument(m) => {
            Status::invalid_argument(m)
        }
        GatewayError::Upstream(m) => Status::internal(m),
        GatewayError::StaleView { lag_ms } => {
            Status::failed_precondition(format!("stale view (lag={lag_ms}ms)"))
        }
        GatewayError::ReadOnlyNamespace => Status::failed_precondition("namespace is read-only"),
        GatewayError::AlreadyExists(m) => Status::already_exists(m),
        GatewayError::CrossShardRename => Status::failed_precondition("EXDEV"),
        GatewayError::FileTooLarge => Status::out_of_range("EFBIG"),
        e @ GatewayError::FileChanged => Status::aborted(e.to_string()),
        // The first three are of the NFS server's own names.
        e @ (GatewayError::NotADirectory
        | GatewayError::IsADirectory
        | GatewayError::DirectoryNotEmpty
        | GatewayError::RightsListFull) => Status::failed_precondition(e.to_string()),
        e @ GatewayError::NameTooLong => Status::invalid_argument(e.to_string()),
        e @ GatewayError::AccessDenied => Status::permission_denied(e.to_string()),
        GatewayError::InsufficientStorage(m) => Status::resource_exhausted(m),
        GatewayError::ServiceUnavailable(m) => Status::unavailable(m),
        GatewayError::PreconditionFailed(m) | GatewayError::TenantShredded(m) => {
            Status::failed_precondition(m)
        }
        // Both NotFound (composition missing) and NamespaceNotFound
        // map to gRPC NOT_FOUND. The S3 layer disambiguates the two
        // for HTTP semantics; native callers don't.
        GatewayError::NotFound(m) | GatewayError::NamespaceNotFound(m) => Status::not_found(m),
        // ADR-008 rev 2 / ADR-014 — the S3 path translates this to a
        // `307 Temporary Redirect` (when `leader_hint` is `Some`) or
        // `503 Service Unavailable` (when `None`). The native gRPC
        // path returns `Unavailable` so the client refreshes
        // topology and retries.
        GatewayError::LeaderUnavailable {
            shard_id,
            leader_hint,
        } => Status::unavailable(format!(
            "leader unavailable for shard {shard_id:?} (hint: {leader_hint:?})"
        )),
        // ADR-042 §4: this variant should be intercepted by the
        // proxy path BEFORE reaching `map_gateway_error` when
        // `KISEKI_NATIVE_PROXY_FALLBACK=on`. When the proxy is
        // disabled (default), surfacing as `Status::unavailable`
        // gives the client the same retry shape as
        // `ServiceUnavailable` — the client refreshes its topology
        // cache and retries the leader directly.
        GatewayError::ForwardToLeader {
            shard_id,
            leader_node_id,
        } => Status::unavailable(format!(
            "forward to leader: shard={shard_id:?} leader={leader_node_id:?}"
        )),
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn workflow_ref_bytes(s: &str) -> Result<Option<[u8; 16]>, Status> {
    if s.is_empty() {
        return Ok(None);
    }
    // workflow_ref is conventionally a UUID string (advisory, see
    // ADR-020 + I-WA1). Anything else is rejected at the boundary so
    // the gateway's per-write counter can attribute correctly.
    let uuid = uuid::Uuid::parse_str(s)
        .map_err(|e| Status::invalid_argument(format!("workflow_ref: {e}")))?;
    Ok(Some(*uuid.as_bytes()))
}

/// For a call that is carried out whatever the object is by now.
#[allow(clippy::result_large_err)]
fn refuse_condition(cf: &np::ControlFields) -> Result<(), Status> {
    match cf.conditional {
        Some(_) => Err(Status::unimplemented("a condition on this call")),
        None => Ok(()),
    }
}

#[allow(clippy::result_large_err)]
fn write_conditional_from(cf: &np::ControlFields) -> Result<Option<WriteConditional>, Status> {
    use np::control_fields::Conditional;
    let Some(cond) = cf.conditional.as_ref() else {
        return Ok(None);
    };
    Ok(Some(match cond {
        Conditional::IfNoneMatch(_) => WriteConditional::IfNoneMatch,
        Conditional::IfMatch(et) => {
            if et.value.len() != 16 {
                return Err(Status::invalid_argument("if_match etag must be 16 bytes"));
            }
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&et.value);
            WriteConditional::IfMatch(CompositionId(uuid::Uuid::from_bytes(bytes)))
        }
        Conditional::IfVersionMatch(_) => {
            return Err(Status::unimplemented("if_version_match not yet supported"));
        }
    }))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ---------------------------------------------------------------------
// ServerImpl handler methods (binding-agnostic)
// ---------------------------------------------------------------------
//
// ADR-042 §1.8 enforcement: every handler reads request-source identity
// only through `&dyn RequestPrincipal`. The tonic-shaped
// `GatewayDataService` trait impl lives in [`super::grpc::adapter`];
// other bindings (TCP-framed-postcard, ibverbs, libfabric/cxi) ship
// their own adapter to the same inherent surface.
//
// Streaming methods (`put_object_stream`, `get_object_stream`,
// `put_part`, `read_stream`, `write_stream`) live exclusively in the
// adapter: they buffer/frame on the binding-specific stream type and
// then call into the unary inherent methods here. This module never
// references `tonic::Streaming`.
//
// POSIX-only methods (`path_lookup`, `open`, `read`, `write`, `close`,
// `setattr`, `getattr`, `read_dir`, `mkdir`, `unlink`,
// `rename_within_shard`) are not bridged in this phase; the adapter
// returns `Unimplemented` directly.

impl ServerImpl {
    // ----- Object verbs -----

    /// Native binding-agnostic `PutObject` handler. Validates the
    /// idempotency key + per-tenant SAN, resolves the conditional
    /// pre-flight, and writes through the gateway. Returns the
    /// composition's identity + ETag-equivalent metadata.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control frame /
    /// tenant / namespace id; `Status::PermissionDenied` when the
    /// SAN payload tenant doesn't match the request tenant;
    /// `Status::FailedPrecondition` on a failing conditional;
    /// `Status::Unavailable` on gateway-side write failure.
    pub async fn put_object(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::PutObjectRequest,
    ) -> Result<np::PutObjectResponse, Status> {
        self.put_object_as(principal, req, WriteSurface::Native)
            .await
    }

    /// [`Self::put_object`] for an explicit write surface. The tcp-framed
    /// `put_object_posix` verb passes [`WriteSurface::Fuse`]: a POSIX write
    /// is never fast-acked (ADR-047 F-3), and when it would be re-issued to
    /// the shard leader as a native (fast-ackable) `PutObject` it is refused
    /// with `Unavailable` instead (I-V3, the FUSE escalation).
    ///
    /// # Errors
    /// As [`Self::put_object`].
    pub async fn put_object_as(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::PutObjectRequest,
        surface: WriteSurface,
    ) -> Result<np::PutObjectResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let conditional = write_conditional_from(cf)?;
        let workflow_ref = workflow_ref_bytes(&cf.workflow_ref)?;
        let unattributed = self
            .apply_workflow_ref_policy(principal, tenant, workflow_ref.is_some())
            .await?;

        // Nobody could reach it (ADR-059 D1).
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name required"));
        }
        let name = Some(req.name.clone());
        // ADR-042 §4 — when the proxy fallback is enabled, route writes
        // through `write_with_forwarding` so we can observe a
        // `GatewayError::ForwardToLeader` hint and proxy to the
        // leader. The wire-level re-issue (this commit) preserves the
        // ORIGINAL inbound request shape so `ControlFields` (including
        // `idempotency_key`) crosses to the leader byte-for-byte; the
        // proxy hop stamps `forwarded_from_node` so the leader's audit
        // log records BOTH origin tenant AND proxying node (audit
        // I-NG1 / finding §M2). Otherwise the legacy `write` path is
        // unchanged.
        let resp = if self.is_proxy_fallback_enabled() {
            // Keep the original request around in case we proxy. We
            // can't reuse `req` after consuming it into WriteRequest
            // below, so clone the bits we need now. Cloning the full
            // PutObjectRequest is acceptable on the proxy *fallback*
            // path (< 5 % of writes per ADR-042 §4 "Consequences");
            // the steady-state direct-dial path doesn't enter this
            // branch.
            let original_proxy_req = req.clone();
            // I-NG5 is not built: the key is carried, and nothing below
            // recognises a repeated request by it yet.
            // I-NG1 / finding §M2: forward `forwarded_from_node` so
            // the leader (or single-leader backend) records both the
            // originating tenant AND the proxying node in audit.
            let wreq = WriteRequest {
                who: who.clone(),
                namespace_id: ns,
                data: req.data,
                name,
                conditional,
                workflow_ref,
                idempotency_key: Some(cf.idempotency_key.clone()),
                forwarded_from_node: cf.forwarded_from_node,
                comp_id_override: None,
                tier: None,
                // ADR-047: a native object write is async-ack-eligible
                // (bounded-stale per ADR-014); a POSIX one is not.
                surface,
                continues: None,
                content_type: None,
            };
            match self.ops.write_with_forwarding(wreq).await {
                Ok(r) => r,
                Err(GatewayError::ForwardToLeader {
                    shard_id,
                    leader_node_id,
                }) => {
                    if !surface.is_async_ack_eligible() {
                        // The proxy re-issue is a native PutObject, which
                        // the leader would fast-ack. Refuse; the client
                        // retries (I-V3, the FUSE escalation).
                        return Err(Status::unavailable(format!(
                            "POSIX write not proxied to the shard leader (it would be fast-acked): shard={shard_id:?} leader={leader_node_id:?}"
                        )));
                    }
                    if let Some(pc) = self.proxy_client() {
                        // Wire-level re-issue: dial the leader's
                        // GatewayDataService::put_object and return
                        // the leader's response unchanged. The hop
                        // count starts at the value carried by the
                        // INCOMING request's metadata (a chain of
                        // forwards bumps it; clients start at 0).
                        // ServerImpl doesn't see tonic::Request, so
                        // hop_count detection from the inbound
                        // metadata is a follow-up — for now start
                        // every server-initiated forward at hop 0,
                        // which is the most defensive interpretation
                        // (the gate-1 cap fires after MAX_PROXY_HOPS
                        // server-initiated forwards). A client-side
                        // adapter that tracks incoming hop count
                        // would replace this `0` with the real value.
                        match pc
                            .forward_put_object(leader_node_id, 0, original_proxy_req)
                            .await
                        {
                            Ok(leader_resp) => {
                                tracing::debug!(
                                    shard_id = %shard_id.0,
                                    leader_node_id = leader_node_id.0,
                                    "ADR-042 §4 proxy fallback: wire-level re-issue succeeded",
                                );
                                return Ok(leader_resp);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    shard_id = %shard_id.0,
                                    leader_node_id = leader_node_id.0,
                                    error = %e,
                                    "ADR-042 §4 proxy fallback: wire-level re-issue failed",
                                );
                                return Err(Status::unavailable(format!(
                                    "proxy forward to leader failed: shard={shard_id:?} leader={leader_node_id:?} error={e}",
                                )));
                            }
                        }
                    }
                    return Err(Status::unavailable(format!(
                        "forward to leader: shard={shard_id:?} leader={leader_node_id:?}"
                    )));
                }
                Err(e) => return Err(map_gateway_error(e)),
            }
        } else {
            let wreq = WriteRequest {
                who: who.clone(),
                namespace_id: ns,
                data: req.data,
                name,
                conditional,
                workflow_ref,
                idempotency_key: Some(cf.idempotency_key.clone()),
                forwarded_from_node: cf.forwarded_from_node,
                comp_id_override: None,
                tier: None,
                // ADR-047: a native object write is async-ack-eligible
                // (bounded-stale per ADR-014); a POSIX one is not.
                surface,
                continues: None,
                content_type: None,
            };
            self.ops.write(wreq).await.map_err(map_gateway_error)?
        };
        self.count_unattributed(unattributed, cf, tenant);
        Ok(np::PutObjectResponse {
            composition_id: Some(comp_to_proto(resp.composition_id)),
            size: resp.bytes_written,
            etag: Some(etag_for(resp.composition_id)),
        })
    }

    /// Native `GetObject` handler — fetches an object's bytes by
    /// `(tenant, namespace, composition_id)` after enforcing the
    /// SAN-vs-payload tenant check. The response carries the full
    /// object body inline; range support lives in the dedicated
    /// `get_object_range` slice when it ships.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / namespace
    /// / composition id; `Status::PermissionDenied` on SAN mismatch;
    /// `Status::NotFound` when the composition doesn't exist;
    /// `Status::Unavailable` on gateway-side read failure.
    pub async fn get_object(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::GetObjectRequest,
    ) -> Result<np::GetObjectResponse, Status> {
        self.get_object_as(principal, req, crate::ops::ReadSurface::Object)
            .await
    }

    /// [`Self::get_object`] for an explicit read surface. The tcp-framed
    /// `get_object_posix` verb passes [`crate::ops::ReadSurface::Posix`], so
    /// the read meets the POSIX read floor first (I-V3, the FUSE escalation).
    ///
    /// # Errors
    /// As [`Self::get_object`].
    pub async fn get_object_as(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::GetObjectRequest,
        surface: crate::ops::ReadSurface,
    ) -> Result<np::GetObjectResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let length = if req.range_end == 0 || req.range_end <= req.range_start {
            u64::MAX
        } else {
            req.range_end - req.range_start
        };
        let read_after = |composition_id, surface| {
            self.ops.read(ReadRequest {
                who: who.clone(),
                namespace_id: ns,
                composition_id,
                offset: req.range_start,
                length,
                surface,
            })
        };
        let read = |composition_id| read_after(composition_id, surface);
        let (comp, resp) = match req.key {
            Some(np::get_object_request::Key::CompositionId(id)) => {
                let comp = comp_from_proto(Some(&id))?;
                (
                    comp,
                    self.while_named((&who, ns), comp, surface, |met| read_after(comp, met))
                        .await?,
                )
            }
            Some(np::get_object_request::Key::Name(name)) => {
                if name.is_empty() {
                    return Err(Status::invalid_argument("name must be non-empty"));
                }
                let lookup = || self.ops.lookup_object_by_name(&who, ns, &name);
                crate::ops::read_named(lookup, read)
                    .await
                    .map_err(map_gateway_error)?
                    .ok_or_else(|| Status::not_found(format!("name not found: {name}")))?
            }
            None => {
                return Err(Status::invalid_argument(
                    "key required (name | composition_id)",
                ));
            }
        };
        Ok(np::GetObjectResponse {
            size: resp.data.len() as u64,
            content_type: resp.content_type.unwrap_or_default(),
            etag: Some(etag_for(comp)),
            data: resp.data,
            sealed_chunks: Vec::new(),
        })
    }

    /// What `read` says of the object `id`, if a name leads to it. An id is
    /// not a way in: whoever remembers the one of a version that was replaced
    /// does not reach it (ADR-059 D1). One that has no name, one of another
    /// tenant, one that they may not know of and one that is not there are answered
    /// alike, and after the same time: any of them may still be on its way to this
    /// node. `read` gets the floor that is left for it to meet.
    async fn while_named<T, R>(
        &self,
        (who, ns): (&Requester, NamespaceId),
        id: CompositionId,
        surface: crate::ops::ReadSurface,
        read: impl Fn(crate::ops::ReadSurface) -> R,
    ) -> Result<T, Status>
    where
        R: std::future::Future<Output = Result<T, GatewayError>>,
    {
        use crate::ops::ReadSurface;
        let mut floor = surface;
        let mut until = None;
        loop {
            let name = self.ops.current_name(who, ns, id, floor).await;
            // That was the floor's one round for this request.
            if surface == ReadSurface::Posix {
                floor = ReadSurface::PosixFloorMet;
            }
            if name.map_err(map_gateway_error)?.is_some() {
                // What an id leads to does not change. One that `who` may not know
                // of is "not found" too, and must not be so any sooner.
                match read(floor).await {
                    Err(GatewayError::NotFound(_)) => {}
                    answer => return answer.map_err(map_gateway_error),
                }
            }
            let now = std::time::Instant::now();
            let until = *until.get_or_insert_with(|| now + gateway_read_retry_budget());
            if now >= until {
                let missing = kiseki_composition::CompositionError::CompositionNotFound(id);
                let missing = GatewayError::NotFound(missing.to_string());
                return Err(map_gateway_error(missing));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Native `DeleteObject` handler — removes a composition by id.
    /// Only the current version of a name: see [`Self::while_named`].
    /// Idempotent: deleting an already-absent id returns success
    /// without surfacing a `NotFound` (matches S3 semantics).
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / ids;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::Unavailable` on gateway-side delete failure.
    pub async fn delete_object(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::DeleteObjectRequest,
    ) -> Result<np::DeleteObjectResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        refuse_condition(cf)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let comp = comp_from_proto(req.composition_id.as_ref())?;
        // On a node that has every change acknowledged before: what was
        // replaced since the client looked is not there any more.
        let floor = crate::ops::ReadSurface::Posix;
        let name = self.ops.current_name(&who, ns, comp, floor).await;
        if name.map_err(map_gateway_error)?.is_none() {
            return Ok(np::DeleteObjectResponse { removed: false });
        }
        match self.ops.delete(&who, ns, comp).await {
            Ok(()) => Ok(np::DeleteObjectResponse { removed: true }),
            Err(GatewayError::NotFound(_)) => Ok(np::DeleteObjectResponse { removed: false }),
            Err(e) => Err(map_gateway_error(e)),
        }
    }

    /// Native `HeadObject` handler — returns metadata (size,
    /// composition fingerprint, conditional witness fields) without
    /// transferring the object body. Cheaper than `get_object` when
    /// the caller only needs to check existence / pre-flight a
    /// conditional.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / ids;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::NotFound` when the composition doesn't exist.
    pub async fn head_object(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::HeadObjectRequest,
    ) -> Result<np::HeadObjectResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let read = |id| self.ops.attributes(&who, ns, id);
        let (comp, resp) = match req.key {
            Some(np::head_object_request::Key::CompositionId(id)) => {
                let comp = comp_from_proto(Some(&id))?;
                let surface = crate::ops::ReadSurface::Object;
                (
                    comp,
                    self.while_named((&who, ns), comp, surface, |_| read(comp))
                        .await?,
                )
            }
            Some(np::head_object_request::Key::Name(name)) => {
                let lookup = || self.ops.lookup_object_by_name(&who, ns, &name);
                crate::ops::read_named(lookup, read)
                    .await
                    .map_err(map_gateway_error)?
                    .ok_or_else(|| Status::not_found(format!("name not found: {name}")))?
            }
            None => return Err(Status::invalid_argument("key required")),
        };
        Ok(np::HeadObjectResponse {
            size: resp.size,
            content_type: resp.content_type.unwrap_or_default(),
            etag: Some(etag_for(comp)),
            last_modified_millis_since_epoch: resp.written_ms.unwrap_or(0),
        })
    }

    /// Native `ListObjects` handler — paginates the
    /// `(name, composition_id)` bindings inside a namespace. Uses
    /// the gateway's prefix-scan path; the response carries a
    /// continuation token when results are truncated.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / namespace;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::Unavailable` on gateway-side iterator failure.
    pub async fn list_objects(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::ListObjectsRequest,
    ) -> Result<np::ListObjectsResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        let prefix = if req.prefix.is_empty() {
            None
        } else {
            Some(req.prefix.as_str())
        };
        let mut entries = self
            .ops
            .list_named(&who, ns, prefix)
            .await
            .map_err(map_gateway_error)?;
        if req.limit > 0 && entries.len() > req.limit as usize {
            entries.truncate(req.limit as usize);
        }
        let objects = entries
            .into_iter()
            .map(|listed| np::ObjectSummary {
                name: listed.key,
                composition_id: Some(comp_to_proto(listed.object)),
                size: listed.size,
                etag: Some(etag_for(listed.object)),
                last_modified_millis_since_epoch: listed.written_ms,
            })
            .collect();
        Ok(np::ListObjectsResponse {
            objects,
            // v1 returns full result; pagination wiring lands in Phase 4.
            continuation: Vec::new(),
        })
    }

    /// Native `LookupByName` handler — resolves
    /// `(namespace, name) → composition_id`. Cheaper than
    /// `head_object` when the caller already has the name and just
    /// needs the id for a follow-up read.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / namespace;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::NotFound` when the name has no binding.
    pub async fn lookup_by_name(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::LookupByNameRequest,
    ) -> Result<np::LookupByNameResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name required"));
        }
        let comp = self
            .ops
            .lookup_object_by_name(&who, ns, &req.name)
            .await
            .map_err(map_gateway_error)?
            .ok_or_else(|| Status::not_found(format!("name not found: {}", req.name)))?;
        Ok(np::LookupByNameResponse {
            composition_id: Some(comp_to_proto(comp)),
        })
    }

    // ----- Multipart -----

    /// Native `InitMultipart` handler — opens a multipart upload
    /// session and returns the opaque `upload_id` clients use to
    /// stream subsequent parts. Held server-side until
    /// `complete_multipart` or `abort_multipart`.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / namespace;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::Unavailable` if the upload-id store is exhausted.
    pub async fn init_multipart(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::InitMultipartRequest,
    ) -> Result<np::InitMultipartResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        // I-NG19: refused at init, before any part is buffered
        // (adversary F1: multipart bypassed the policy).
        self.apply_workflow_ref_policy(
            principal,
            tenant,
            workflow_ref_bytes(&cf.workflow_ref)?.is_some(),
        )
        .await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name required"));
        }
        let raw = self
            .ops
            .start_multipart(&who, ns, &req.name)
            .await
            .map_err(map_gateway_error)?;
        Ok(np::InitMultipartResponse {
            upload_id: self.sign_upload_id(tenant, ns, &raw.id)?,
        })
    }

    /// Buffer-then-call entry point for multipart `PutPart` —
    /// stream-handling lives on the binding adapter, the handler
    /// just consumes the assembled `(header, data)` pair.
    /// Native `PutPartBuffered` handler — buffers a single part
    /// inside an in-flight multipart upload. The "buffered" suffix
    /// disambiguates it from a future stream-cap variant that
    /// auto-promotes to multipart for large objects.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / `upload_id`
    /// / part number; `Status::PermissionDenied` on SAN mismatch;
    /// `Status::NotFound` for an unknown `upload_id`;
    /// `Status::Unavailable` on backing-store write failure.
    pub async fn put_part_buffered(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        header: np::PutPartHeader,
        data: Vec<u8>,
    ) -> Result<np::PutPartResponse, Status> {
        // The part names its tenant; the certificate must match it and the
        // signed upload_id must belong to it (it checked neither before).
        let cf = require_control(&header.control)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let upload = self
            .open_upload_id(principal, &header.upload_id, &who)
            .await?;
        let etag = self
            .ops
            .upload_part(&upload, header.part_number, &data)
            .await
            .map_err(map_gateway_error)?;
        Ok(np::PutPartResponse {
            etag: Some(np::Etag {
                value: etag.into_bytes(),
            }),
            size: data.len() as u64,
        })
    }

    /// Native `CompleteMultipart` handler — finalises a multipart
    /// upload. The object is the parts that the request lists, by their
    /// numbers, ascending, and the `ETag`s that the client was told; a
    /// request that lists none means every part.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / `upload_id`,
    /// when a part's data is gone, or for a list that does not fit the
    /// upload; `Status::PermissionDenied` on SAN mismatch; `Status::NotFound` for an unknown `upload_id`;
    /// `Status::Unavailable` on gateway-side write failure.
    pub async fn complete_multipart(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::CompleteMultipartRequest,
    ) -> Result<np::CompleteMultipartResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        refuse_condition(cf)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        // I-NG19: the call that creates the object is gated on its own
        // `workflow_ref`, and counted once it succeeds (adversary F1).
        let unattributed = self
            .apply_workflow_ref_policy(
                principal,
                tenant,
                workflow_ref_bytes(&cf.workflow_ref)?.is_some(),
            )
            .await?;
        let upload = self.open_upload_id(principal, &req.upload_id, &who).await?;
        // A client that lists nothing means every part.
        let listed = |part: np::PartEtag| {
            let etag = part.etag.unwrap_or_default().value;
            ListedPart {
                number: part.part_number,
                etag: String::from_utf8_lossy(&etag).into_owned(),
            }
        };
        let parts: Vec<ListedPart> = req.parts.into_iter().map(listed).collect();
        let parts = (!parts.is_empty()).then_some(parts.as_slice());
        let comp = self
            .ops
            .complete_parts(&upload, None, parts)
            .await
            .map_err(map_gateway_error)?;
        self.count_unattributed(unattributed, cf, tenant);
        Ok(np::CompleteMultipartResponse {
            composition_id: Some(comp_to_proto(comp)),
            size: 0,
            etag: Some(etag_for(comp)),
        })
    }

    /// Native `AbortMultipart` handler — drops the buffered parts
    /// for an in-flight upload and releases the `upload_id`.
    /// A forged, unsigned or other-tenant id is `PermissionDenied`
    /// (ADR-042 §11.1). Not idempotent: a second abort, or one of a
    /// completed upload, is `NotFound`. It is `Unavailable` while a refused
    /// completion can still get into the log (ADR-047 R3-6).
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / `upload_id`;
    /// `Status::PermissionDenied` on SAN mismatch.
    pub async fn abort_multipart(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::AbortMultipartRequest,
    ) -> Result<np::AbortMultipartResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let upload = self.open_upload_id(principal, &req.upload_id, &who).await?;
        self.ops
            .abort_multipart(&upload)
            .await
            .map_err(map_gateway_error)?;
        Ok(np::AbortMultipartResponse {})
    }

    // ----- Lease verbs -----

    /// Native `AcquireLease` handler — issues a fresh lease for
    /// `(tenant, namespace, resource)`. Mirrors `NFSv4` OPEN-class
    /// semantics: the lease grants the caller exclusive or shared
    /// access for the requested mode and is renewed via
    /// `renew_lease` on the configured cadence.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / lease
    /// request; `Status::PermissionDenied` on SAN mismatch;
    /// `Status::AlreadyExists` if a conflicting lease is held;
    /// `Status::Unavailable` if the lease store is degraded.
    pub async fn acquire_lease(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::AcquireLeaseRequest,
    ) -> Result<np::AcquireLeaseResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        self.enforce_tenant(principal, tenant).await?;
        let ns = ns_from_proto(req.namespace_id.as_ref())?;
        // Cap TTL at 5 min (300_000 ms) per ADR-042 §7.
        let ttl_ms = req.requested_ttl_ms.min(300_000);
        let lease_id_seed: [u8; 16] = uuid::Uuid::new_v4().into_bytes();
        let lease_holder_principal = lease_holder_principal_for(principal, &tenant);
        let actor = lease_holder_principal.clone();
        self.audit_lease(
            tenant,
            &actor,
            audit_text![
                "AcquireLease requested: namespace ",
                ns,
                " inode ",
                req.inode,
                " ttl ",
                ttl_ms,
                " ms"
            ],
        )
        .await?;
        let outcome = self.lease_store.acquire(
            tenant,
            ns,
            req.inode,
            lease_holder_principal,
            ttl_ms,
            lease_id_seed,
            now_ms(),
        );
        let resp = match outcome {
            AcquireOutcome::Granted(g) => {
                self.audit_lease_outcome(
                    tenant,
                    &actor,
                    audit_text![
                        "AcquireLease granted: namespace ",
                        ns,
                        " inode ",
                        req.inode,
                        " lease ",
                        uuid::Uuid::from_bytes(g.lease_id),
                        " fencing ",
                        g.fencing_token,
                        " ttl ",
                        g.ttl_ms,
                        " ms"
                    ],
                )
                .await;
                np::AcquireLeaseResponse {
                    outcome: Some(np::acquire_lease_response::Outcome::Grant(np::LeaseGrant {
                        lease_id: g.lease_id.to_vec(),
                        fencing_token: g.fencing_token,
                        ttl_ms: g.ttl_ms,
                        expires_at_millis_since_epoch: g.expires_at_millis_since_epoch,
                    })),
                }
            }
            AcquireOutcome::Held {
                holder_principal,
                ttl_remaining_ms,
            } => {
                self.audit_lease_outcome(
                    tenant,
                    &actor,
                    audit_text![
                        "AcquireLease refused: inode ",
                        req.inode,
                        " held, ",
                        ttl_remaining_ms,
                        " ms remaining"
                    ],
                )
                .await;
                np::AcquireLeaseResponse {
                    outcome: Some(np::acquire_lease_response::Outcome::Held(np::LeaseHeld {
                        holder_principal,
                        ttl_remaining_ms,
                    })),
                }
            }
            AcquireOutcome::Draining {
                quiesce_window_remaining_ms,
            } => {
                self.audit_lease_outcome(
                    tenant,
                    &actor,
                    audit_text!["AcquireLease refused: inode ", req.inode, " node draining"],
                )
                .await;
                np::AcquireLeaseResponse {
                    outcome: Some(np::acquire_lease_response::Outcome::Draining(
                        np::NodeDraining {
                            quiesce_window_remaining_ms,
                        },
                    )),
                }
            }
        };
        Ok(resp)
    }

    /// Native `RenewLease` handler — extends the deadline on an
    /// existing lease. Returns the new expiry. Failing to renew
    /// before the deadline relinquishes the lease (no separate
    /// "lost lease" notification — clients re-acquire on demand).
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / lease id;
    /// `Status::PermissionDenied` on SAN mismatch or lease holder
    /// mismatch; `Status::NotFound` for an unknown / expired lease.
    pub async fn renew_lease(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::RenewLeaseRequest,
    ) -> Result<np::RenewLeaseResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        self.enforce_tenant(principal, tenant).await?;
        let lease_holder_principal = lease_holder_principal_for(principal, &tenant);
        if req.lease_id.len() != 16 {
            return Err(Status::invalid_argument("lease_id must be 16 bytes"));
        }
        let mut lid = [0u8; 16];
        lid.copy_from_slice(&req.lease_id);
        let ttl_ms = req.ttl_ms.min(300_000);
        let outcome = self
            .lease_store
            .renew(lid, &lease_holder_principal, ttl_ms, now_ms());
        let resp = match outcome {
            RenewOutcome::Renewed(g) => np::RenewLeaseResponse {
                outcome: Some(np::renew_lease_response::Outcome::Grant(np::LeaseGrant {
                    lease_id: g.lease_id.to_vec(),
                    fencing_token: g.fencing_token,
                    ttl_ms: g.ttl_ms,
                    expires_at_millis_since_epoch: g.expires_at_millis_since_epoch,
                })),
            },
            RenewOutcome::Expired {
                current_fencing_token,
                current_holder_principal,
            } => np::RenewLeaseResponse {
                outcome: Some(np::renew_lease_response::Outcome::Expired(
                    np::LeaseExpired {
                        current_fencing_token,
                        current_holder_principal,
                    },
                )),
            },
            RenewOutcome::NotFound => {
                return Err(Status::not_found("lease_id not found"));
            }
        };
        Ok(resp)
    }

    /// Native `ReleaseLease` handler — voluntarily relinquishes a
    /// lease before its deadline. Idempotent: releasing an unknown
    /// lease returns success.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / lease id;
    /// `Status::PermissionDenied` on SAN mismatch or lease holder
    /// mismatch.
    pub async fn release_lease(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::ReleaseLeaseRequest,
    ) -> Result<np::ReleaseLeaseResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        self.enforce_tenant(principal, tenant).await?;
        let lease_holder_principal = lease_holder_principal_for(principal, &tenant);
        if req.lease_id.len() != 16 {
            return Err(Status::invalid_argument("lease_id must be 16 bytes"));
        }
        let mut lid = [0u8; 16];
        lid.copy_from_slice(&req.lease_id);
        let lease = uuid::Uuid::from_bytes(lid);
        self.audit_lease(
            tenant,
            &lease_holder_principal,
            audit_text!["ReleaseLease requested: lease ", lease],
        )
        .await?;
        let (outcome, result) = match self.lease_store.release(lid, &lease_holder_principal) {
            ReleaseOutcome::Released => (
                audit_text!["ReleaseLease released: lease ", lease],
                Ok(np::ReleaseLeaseResponse {}),
            ),
            ReleaseOutcome::NotFound => (
                audit_text!["ReleaseLease refused: lease ", lease, " not found"],
                Err(Status::not_found("lease_id not found")),
            ),
            ReleaseOutcome::NotHolder => (
                audit_text![
                    "ReleaseLease refused: lease ",
                    lease,
                    " not held by the caller"
                ],
                Err(Status::permission_denied("release_lease: not the holder")),
            ),
        };
        self.audit_lease_outcome(tenant, &lease_holder_principal, outcome)
            .await;
        result
    }

    // ----- DEK fetch -----
    //
    // The gateway is NOT the keymanager — these RPCs forward verified
    // tickets to `kiseki-keymanager` which holds the master keys. v1
    // calls into the gateway-local verify path so the wire surface is
    // exercised; Phase 4 wires the keymanager forward path.

    /// Native `FetchDek` handler — returns a single
    /// data-encryption-key wrapping for the requested
    /// `(tenant, epoch)` pair. Used by the client when it has to
    /// decrypt a single composition; the server never returns
    /// plaintext DEK material — it always returns wrapped material
    /// the client unwraps locally with its tenant KEK.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / tenant /
    /// epoch; `Status::PermissionDenied` on SAN mismatch;
    /// `Status::NotFound` for an epoch the keymanager doesn't carry.
    pub async fn fetch_dek(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::FetchDekRequest,
    ) -> Result<np::FetchDekResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        self.enforce_tenant(principal, tenant).await?;
        let outcome = match super::dek_fetch_ticket::verify_and_decode(
            &self.signing_keys,
            &req.dek_fetch_ticket,
            &tenant,
            now_ms(),
        ) {
            Ok(_) => np::fetch_dek_response::Outcome::Invalid(np::InvalidDekTicket {
                // Phase 4: forward to keymanager + return the real DEK
                // bytes here. v1 returns InvalidDekTicket{not_wired_yet}
                // so callers know the ticket parsed but the keymanager
                // round-trip is not in this build.
                reason: "keymanager_not_wired_in_phase_2".into(),
            }),
            Err(e) => np::fetch_dek_response::Outcome::Invalid(np::InvalidDekTicket {
                reason: format!("{e}"),
            }),
        };
        Ok(np::FetchDekResponse {
            outcome: Some(outcome),
        })
    }

    /// Native `BatchFetchDek` handler — `fetch_dek` over multiple
    /// `(tenant, epoch)` pairs in a single round-trip. Used by the
    /// client when warming a fresh decrypt cache (e.g. immediately
    /// after a long-running training-loop client reconnects).
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control / batch
    /// shape; `Status::PermissionDenied` on SAN mismatch; per-entry
    /// failures are reported inline in the response (the call
    /// itself succeeds even if individual entries miss).
    pub async fn batch_fetch_dek(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::BatchFetchDekRequest,
    ) -> Result<np::BatchFetchDekResponse, Status> {
        let cf = require_control(&req.control)?;
        validate_idempotency_key(&cf.idempotency_key)?;
        let tenant = org_from_proto(cf.tenant_id.as_ref())?;
        self.enforce_tenant(principal, tenant).await?;
        if req.dek_fetch_tickets.len() > MAX_BATCH_DEK_TICKETS {
            return Err(Status::invalid_argument(format!(
                "batch_too_large: max {MAX_BATCH_DEK_TICKETS} tickets per request"
            )));
        }
        let outcomes = req
            .dek_fetch_tickets
            .into_iter()
            .map(|t| {
                let outcome = match super::dek_fetch_ticket::verify_and_decode(
                    &self.signing_keys,
                    &t,
                    &tenant,
                    now_ms(),
                ) {
                    Ok(_) => np::fetch_dek_response::Outcome::Invalid(np::InvalidDekTicket {
                        reason: "keymanager_not_wired_in_phase_2".into(),
                    }),
                    Err(e) => np::fetch_dek_response::Outcome::Invalid(np::InvalidDekTicket {
                        reason: format!("{e}"),
                    }),
                };
                np::FetchDekResponse {
                    outcome: Some(outcome),
                }
            })
            .collect();
        Ok(np::BatchFetchDekResponse { outcomes })
    }

    // ----- Topology -----

    /// Native `GetTenantKeyState` (I-CC12, ADR-031 §7): whether the caller's
    /// own tenant still has its keys.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for a malformed tenant;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::Unavailable` when no key source answers.
    pub async fn get_tenant_key_state(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::GetTenantKeyStateRequest,
    ) -> Result<np::GetTenantKeyStateResponse, Status> {
        let tenant = org_from_proto(req.tenant_id.as_ref())?;
        let who = self.requester(principal, tenant).await?;
        let (state, age) = match self
            .ops
            .tenant_key_state(&who)
            .await
            .map_err(map_gateway_error)?
        {
            crate::ops::TenantKeyState::Healthy { age } => (np::TenantKeyState::Healthy, age),
            crate::ops::TenantKeyState::Destroyed => {
                (np::TenantKeyState::Destroyed, std::time::Duration::ZERO)
            }
        };
        Ok(np::GetTenantKeyStateResponse {
            state: state as i32,
            // Rounded up: a client may think an answer older, never newer.
            age_ms: u64::try_from(age.as_micros().div_ceil(1000)).unwrap_or(u64::MAX),
        })
    }

    /// Native `GetTopology` handler — returns the cluster topology
    /// snapshot the client uses to drive shard-aware routing. The
    /// response carries the current topology version + the per-
    /// shard leader endpoints; the client refreshes on TTL via the
    /// 30 s safety net documented in ADR-042 §4.
    ///
    /// # Errors
    /// `Status::InvalidArgument` for malformed control;
    /// `Status::PermissionDenied` on SAN mismatch;
    /// `Status::Unavailable` if the topology cache is uninitialised.
    pub async fn get_topology(
        &self,
        principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
        req: np::GetTopologyRequest,
    ) -> Result<np::TopologyInfo, Status> {
        let tenant = org_from_proto(req.tenant_id.as_ref())?;
        self.enforce_tenant(principal, tenant).await?;
        let current = self.topology.version.load(Ordering::SeqCst);
        if req.known_topology_version > 0 && req.known_topology_version == current {
            // 304-equivalent — empty payload, just the version stamp.
            return Ok(np::TopologyInfo {
                topology_version: current,
                nodes: Vec::new(),
                shards: Vec::new(),
            });
        }
        let snap = self.topology.snapshot.read();
        let shards = snap
            .shards_by_tenant
            .get(&tenant)
            .cloned()
            .unwrap_or_default();
        Ok(np::TopologyInfo {
            topology_version: current,
            nodes: snap.nodes.clone(),
            shards,
        })
    }
}

/// Lease-holder principal string: canonical SAN when present
/// (production mTLS posture), tenant UUID otherwise (unit-test /
/// plaintext dev mode). Shared by `acquire_lease`, `renew_lease`,
/// `release_lease` so the derivation rule is one place.
fn lease_holder_principal_for(
    principal: &dyn kiseki_proto::native_contract::RequestPrincipal,
    tenant: &OrgId,
) -> String {
    let san = principal.cert_san_canonical();
    if san.is_empty() {
        tenant.0.to_string()
    } else {
        san.to_string()
    }
}

// Silence unused warnings for ID conversion helpers exposed for Phase 5+.
#[doc(hidden)]
#[must_use]
pub fn __keep_helpers_alive() -> (kiseki_proto::v1::OrgId, kiseki_proto::v1::NamespaceId) {
    (
        org_to_proto(OrgId(uuid::Uuid::nil())),
        ns_to_proto(NamespaceId(uuid::Uuid::nil())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem_gateway::InMemoryGateway;
    use kiseki_chunk::ChunkStore;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;

    fn make_server() -> (Arc<InMemoryGateway>, ServerImpl) {
        let gw = Arc::new(InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
        ));
        let signing = Arc::new(SigningKeys::new(
            &SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
            60_000,
        ));
        let server = ServerImpl::new(gw.clone() as Arc<dyn GatewayOps>, signing);
        (gw, server)
    }

    fn org() -> OrgId {
        OrgId(uuid::Uuid::from_bytes([1; 16]))
    }
    fn ns() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_bytes([2; 16]))
    }

    fn ctrl() -> np::ControlFields {
        np::ControlFields {
            tenant_id: Some(org_to_proto(org())),
            idempotency_key: vec![0xAB; 8],
            workflow_ref: String::new(),
            cache_hint: None,
            conditional: None,
            forwarded_from_node: None,
        }
    }

    /// Default principal — empty canonical SAN. Triggers the
    /// "interceptor-not-installed" fallback in
    /// `enforce_san_payload_tenant_match` so handler tests aren't
    /// gated on real cert plumbing.
    fn anon_principal() -> super::super::grpc::TonicPrincipal {
        use kiseki_proto::native_contract::ConnectionId;
        super::super::grpc::TonicPrincipal::new(String::new(), ConnectionId(0))
    }

    /// Principal carrying a specific canonical SAN. Used by the
    /// SAN/payload cross-check tests.
    fn principal_with_san(san: &str) -> super::super::grpc::TonicPrincipal {
        use kiseki_proto::native_contract::ConnectionId;
        super::super::grpc::TonicPrincipal::new(san.into(), ConnectionId(0))
    }

    /// I-CC12, I-T1: whether a tenant was shredded is its own business.
    #[tokio::test]
    async fn the_key_state_is_told_to_its_own_tenant_only() {
        let (_gw, svc) = make_server();
        let ask = || np::GetTenantKeyStateRequest {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: org().0.to_string(),
            }),
        };
        let own = principal_with_san(&format!("spiffe://kiseki/tenant/{}", org().0));
        let got = svc.get_tenant_key_state(&own, ask()).await.unwrap();
        assert_eq!(got.state(), np::TenantKeyState::Healthy);
        let other = principal_with_san(&format!("spiffe://kiseki/tenant/{}", uuid::Uuid::max()));
        let err = svc.get_tenant_key_state(&other, ask()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    async fn register_namespace(gw: &InMemoryGateway) {
        use kiseki_common::ids::ShardId;
        use kiseki_composition::namespace::Namespace;
        gw.add_namespace(Namespace {
            id: ns(),
            tenant_id: org(),
            shard_id: ShardId(uuid::Uuid::nil()),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),

            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        })
        .await;
    }

    /// GH #97 regression guard. A single-endpoint native/FUSE/NFS
    /// client against a multi-shard topology maps ~(N-1)/N of its
    /// writes to a shard led by a peer node; without proxy fallback
    /// those `ForwardToLeader` results 5xx as `LeaderUnavailable`
    /// (observed as 394 805 errors / 0 ops on the 2026-05-20 GCP
    /// 18-shard run). The constructed default MUST be `on` so an
    /// out-of-the-box deployment is usable; operators opt back into
    /// ADR-042 §4 explicit-routing-only via the env knob.
    #[test]
    fn proxy_fallback_defaults_on() {
        let (_gw, server) = make_server();
        assert!(
            server.is_proxy_fallback_enabled(),
            "ServerImpl::new() must default proxy fallback ON (GH #97)"
        );
    }

    #[tokio::test]
    async fn put_object_returns_not_found_when_namespace_unregistered() {
        let (_gw, server) = make_server();
        let put = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "hello".into(),
            data: b"world".to_vec(),
        };
        let err = server
            .put_object(&anon_principal(), put)
            .await
            .expect_err("namespace not registered");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn put_object_then_get_object_round_trips_through_native_service() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let put = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "hello".into(),
            data: b"world".to_vec(),
        };
        let resp = server.put_object(&anon_principal(), put).await.unwrap();
        assert_eq!(resp.size, 5);
        let comp = resp.composition_id.expect("composition_id");
        let get = np::GetObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            range_start: 0,
            range_end: 0,
            key: Some(np::get_object_request::Key::CompositionId(comp.clone())),
        };
        let got = server.get_object(&anon_principal(), get).await.unwrap();
        assert_eq!(got.data, b"world");
        assert_eq!(got.size, 5);
    }

    #[tokio::test]
    async fn lookup_by_name_returns_composition_id() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        // PUT under name "alpha".
        let put = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "alpha".into(),
            data: b"data".to_vec(),
        };
        let put_resp = server.put_object(&anon_principal(), put).await.unwrap();
        let lookup = np::LookupByNameRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "alpha".into(),
        };
        let lresp = server
            .lookup_by_name(&anon_principal(), lookup)
            .await
            .unwrap();
        assert_eq!(lresp.composition_id, put_resp.composition_id);
    }

    #[tokio::test]
    async fn put_object_rejects_when_san_tenant_mismatches_payload() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        // Principal carries a canonical SAN whose tenant id !=
        // payload's tenant id. The handler must reject before any
        // gateway work.
        let principal =
            principal_with_san("spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000999");
        let req = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "x".into(),
            data: b"y".to_vec(),
        };
        let err = server
            .put_object(&principal, req)
            .await
            .expect_err("mismatch");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(err.message().contains("san_payload_tenant_mismatch"));
    }

    /// I-NG7: a cross-tenant request is refused *and recorded*, on the
    /// system shard, naming the certificate. It was refused silently.
    /// I-NG11 (Phase 18g B6): the server enforces the per-tenant stream
    /// cap. Opens past the cap are refused with `ResourceExhausted`,
    /// another tenant is unaffected, a released slot is reusable, and a
    /// cap of 0 admits nothing.
    #[test]
    fn the_server_caps_a_tenants_in_flight_streams() {
        let (_gw, server) = make_server();
        let server = server.with_max_streams_per_tenant(2);
        let a = principal_with_san("spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1");
        let b = principal_with_san("spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000b1");
        let first = server.admit_stream(&a).expect("first");
        let _second = server.admit_stream(&a).expect("second");
        let refused = server.admit_stream(&a).expect_err("third is over the cap");
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        assert!(refused.message().contains("native_concurrent_stream_cap"));
        let _other = server
            .admit_stream(&b)
            .expect("another tenant has its own cap");
        drop(first);
        let _again = server
            .admit_stream(&a)
            .expect("a released slot is reusable");

        let (_gw, closed) = make_server();
        let closed = closed.with_max_streams_per_tenant(0);
        assert!(
            closed.admit_stream(&a).is_err(),
            "a cap of 0 admits nothing"
        );
    }

    /// 18g: a stream refused at the cap is counted, so an operator sees
    /// the cap biting (`kiseki_native_stream_cap_rejected_total`); an
    /// admitted stream is not.
    #[test]
    fn a_refused_stream_is_counted() {
        let counter = prometheus::IntCounter::new("t_rejected", "t").expect("counter");
        let (_gw, server) = make_server();
        let server = server
            .with_max_streams_per_tenant(1)
            .with_stream_cap_rejected_counter(counter.clone());
        let a = principal_with_san("spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1");
        let _held = server.admit_stream(&a).expect("first");
        assert_eq!(counter.get(), 0, "an admitted stream was counted");
        let _ = server.admit_stream(&a).expect_err("over the cap");
        let _ = server.admit_stream(&a).expect_err("over the cap");
        assert_eq!(counter.get(), 2);
    }

    /// I-NG7: a stream refused at the I-NG11 cap leaves a security-failure
    /// record naming the refused principal; an admitted stream does not.
    #[tokio::test]
    async fn a_refused_stream_is_recorded() {
        use kiseki_audit::event::AuditEventType;
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (_gw, server) = make_server();
        let server = server
            .with_max_streams_per_tenant(1)
            .with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        let san = "spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1";
        let a = principal_with_san(san);
        let failures = || {
            audit.query(&AuditQuery {
                tenant_id: None,
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 10,
                event_type: Some(AuditEventType::AuthFailure),
            })
        };
        let _held = server.admit_stream_audited(&a).await.expect("first");
        assert!(failures().is_empty(), "an admitted stream was recorded");
        let err = server
            .admit_stream_audited(&a)
            .await
            .expect_err("over the cap");
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        let events = failures();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].actor, san);
        assert!(events[0].tenant_id.is_none(), "{events:?}");
        assert!(
            events[0]
                .description
                .contains("native_concurrent_stream_cap"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_cross_tenant_request_is_recorded() {
        use kiseki_audit::event::AuditEventType;
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (gw, server) = make_server();
        let server = server.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        register_namespace(&gw).await;
        let san = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000999";
        let req = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "x".into(),
            data: b"y".to_vec(),
        };
        let err = server
            .put_object(&principal_with_san(san), req)
            .await
            .expect_err("mismatch");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        let events = audit.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 10,
            event_type: Some(AuditEventType::AuthFailure),
        });
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].actor, san);
        assert!(events[0]
            .description
            .contains("san_payload_tenant_mismatch"));
    }

    /// I-NG19 / ADR-042 §12: a tenant that requires `workflow_ref` on
    /// writes has a write without one refused before any storage work,
    /// with a security-failure record; a write that carries one passes.
    #[tokio::test]
    async fn a_required_workflow_ref_refuses_an_unattributed_write() {
        use kiseki_audit::event::AuditEventType;
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (gw, server) = make_server();
        let server = server
            .with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>)
            .with_workflow_ref_required(std::iter::once(org()).collect());
        register_namespace(&gw).await;
        let put = |name: &str, workflow_ref: &str| np::PutObjectRequest {
            control: Some(np::ControlFields {
                workflow_ref: workflow_ref.into(),
                ..ctrl()
            }),
            namespace_id: Some(ns_to_proto(ns())),
            name: name.into(),
            data: b"y".to_vec(),
        };
        let san = format!("spiffe://kiseki/tenant/{}", org().0);
        let err = server
            .put_object(&principal_with_san(&san), put("bare", ""))
            .await
            .expect_err("a required workflow_ref was missing");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("workflow_ref_required"), "{err:?}");
        let refused = audit.query(&AuditQuery {
            tenant_id: Some(org()),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 10,
            event_type: Some(AuditEventType::AuthFailure),
        });
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].description.contains("workflow_ref_required"));
        assert_eq!(refused[0].actor, san, "the refusal names its caller");
        let lookup = np::LookupByNameRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "bare".into(),
        };
        assert_eq!(
            server
                .lookup_by_name(&anon_principal(), lookup)
                .await
                .expect_err("the refused write was stored")
                .code(),
            tonic::Code::NotFound
        );
        server
            .put_object(
                &anon_principal(),
                put("tagged", "00000000-0000-0000-0000-00000000f00d"),
            )
            .await
            .expect("a write carrying workflow_ref passes");
    }

    /// The object has the parts that the client lists, each with the `ETag`
    /// that it was told.
    #[tokio::test]
    async fn a_native_completion_takes_the_parts_that_it_lists() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let who = anon_principal();
        let init = np::InitMultipartRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "mp".into(),
        };
        let upload_id = server.init_multipart(&who, init).await.unwrap().upload_id;
        let mut parts = Vec::new();
        for (part_number, data) in [(1, "one."), (2, "two."), (3, "three.")] {
            let header = np::PutPartHeader {
                control: Some(ctrl()),
                upload_id: upload_id.clone(),
                part_number,
            };
            let put = server.put_part_buffered(&who, header, data.into()).await;
            let etag = put.unwrap().etag;
            parts.push(np::PartEtag { part_number, etag });
        }
        let complete = |parts: &[np::PartEtag]| np::CompleteMultipartRequest {
            control: Some(ctrl()),
            upload_id: upload_id.clone(),
            parts: parts.to_vec(),
        };
        // What we do not look at is refused, and the upload stays open.
        let absent = np::control_fields::Conditional::IfNoneMatch(np::Empty::default());
        let on_absent = np::ControlFields {
            conditional: Some(absent),
            ..ctrl()
        };
        let mut with_condition = complete(&parts);
        with_condition.control = Some(on_absent.clone());
        let refused = server.complete_multipart(&who, with_condition).await;
        assert_eq!(refused.unwrap_err().code(), tonic::Code::Unimplemented);
        let delete = np::DeleteObjectRequest {
            control: Some(on_absent),
            namespace_id: Some(ns_to_proto(ns())),
            composition_id: Some(comp_to_proto(CompositionId(uuid::Uuid::nil()))),
        };
        let refused = server.delete_object(&who, delete).await;
        assert_eq!(refused.unwrap_err().code(), tonic::Code::Unimplemented);
        let mut wrong = parts.clone();
        wrong[2].etag = wrong[0].etag.clone();
        let refused = server.complete_multipart(&who, complete(&wrong)).await;
        assert_eq!(refused.unwrap_err().code(), tonic::Code::InvalidArgument);
        let listed = [parts[0].clone(), parts[2].clone()];
        let made = server.complete_multipart(&who, complete(&listed)).await;
        let id = comp_from_proto(made.unwrap().composition_id.as_ref()).unwrap();
        let object = kiseki_composition::composition::CompositionOps::get(
            gw.compositions_handle().as_ref(),
            id,
        );
        assert_eq!(object.unwrap().size, 10);
        let named = gw
            .lookup_object_by_name(&Requester::unidentified(org()), ns(), "mp")
            .await
            .unwrap();
        assert_eq!(named, Some(id), "the name that it was started with");
    }

    /// A namespace in which everybody gets as far as a name, and no further.
    struct Hidden;

    #[async_trait::async_trait]
    impl crate::mem_gateway::rights::RightsSource for Hidden {
        async fn namespace(
            &self,
            _: OrgId,
            _: NamespaceId,
            _: std::time::Duration,
        ) -> Result<
            crate::mem_gateway::rights::NamespaceNow,
            crate::mem_gateway::rights::RightsUnavailable,
        > {
            use kiseki_common::rights as r;
            let through = r::Entry {
                who: r::Who::Anyone,
                allow: true,
                rights: r::Rights::of(&[r::Right::Pass]),
                applies_to: r::AppliesTo::ITSELF,
            };
            Ok(crate::mem_gateway::rights::NamespaceNow {
                rights: r::NamespaceRights {
                    list: vec![through],
                    policy: None,
                },
                source: r::Source::Stored,
                judged_by: kiseki_composition::rights::JudgedBy::default(),
            })
        }

        async fn new_namespace(
            &self,
            _: &Requester,
        ) -> Result<
            crate::mem_gateway::rights::MayMake,
            crate::mem_gateway::rights::RightsUnavailable,
        > {
            Err(crate::mem_gateway::rights::RightsUnavailable)
        }
    }

    /// Has a name for everything, and nothing to read. It keeps the floors that it was
    /// asked to meet.
    #[derive(Default)]
    struct NothingToRead(parking_lot::Mutex<Vec<crate::ops::ReadSurface>>);

    #[async_trait::async_trait]
    impl GatewayOps for NothingToRead {
        async fn read(
            &self,
            req: ReadRequest,
        ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
            self.0.lock().push(req.surface);
            Err(GatewayError::NotFound("hidden".into()))
        }

        async fn write(
            &self,
            _: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            unreachable!("nobody writes")
        }

        async fn current_name(
            &self,
            _: &Requester,
            _: NamespaceId,
            _: CompositionId,
            surface: crate::ops::ReadSurface,
        ) -> Result<Option<String>, GatewayError> {
            self.0.lock().push(surface);
            Ok(Some("k".into()))
        }
    }

    /// I-V3's barrier is a round among a shard's voters. An id that stays hidden costs
    /// one, not one for each try.
    #[tokio::test]
    async fn a_hidden_object_costs_one_barrier() {
        use crate::ops::ReadSurface;
        let ops = Arc::new(NothingToRead::default());
        let master = SystemMasterKey::new([0xCC; 32], KeyEpoch(1));
        let signing = Arc::new(SigningKeys::new(&master, 60_000));
        let server = ServerImpl::new(Arc::clone(&ops) as _, signing);
        let id = comp_to_proto(CompositionId(uuid::Uuid::from_u128(1)));
        let get = np::GetObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            range_start: 0,
            range_end: 0,
            key: Some(np::get_object_request::Key::CompositionId(id)),
        };
        let who = anon_principal();
        let asked = server.get_object_as(&who, get, ReadSurface::Posix);
        assert_eq!(asked.await.unwrap_err().code(), tonic::Code::NotFound);
        let met = ops.0.lock();
        assert!(met.len() > 2, "{met:?}");
        assert_eq!(met[0], ReadSurface::Posix);
        assert!(met[1..].iter().all(|m| *m == ReadSurface::PosixFloorMet));
    }

    /// @lemma I-Acc5. Neither the words nor the time of the answer tell an object that
    /// is hidden from the requester from one that is not there.
    #[tokio::test]
    async fn a_hidden_object_is_answered_as_one_that_is_not_there() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let who = anon_principal();
        let put = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "k".into(),
            data: b"data".to_vec(),
        };
        let made = server.put_object(&who, put).await.unwrap();
        let hidden = made.composition_id.unwrap();
        gw.set_rights_source(Arc::new(Hidden));
        let none = comp_to_proto(CompositionId(uuid::Uuid::from_u128(1)));
        let get = |key| np::GetObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            range_start: 0,
            range_end: 0,
            key: Some(key),
        };
        let head = |key| np::HeadObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            key: Some(key),
        };
        let mut told = Vec::new();
        for id in [&hidden, &none] {
            use np::{get_object_request::Key as Get, head_object_request::Key as Head};
            let began = std::time::Instant::now();
            let got = server.get_object(&who, get(Get::CompositionId(id.clone())));
            let got = got.await.unwrap_err();
            assert!(began.elapsed() >= gateway_read_retry_budget());
            let looked = server.head_object(&who, head(Head::CompositionId(id.clone())));
            let looked = looked.await.unwrap_err();
            assert!(began.elapsed() >= 2 * gateway_read_retry_budget());
            told.push([got, looked].map(|s| (s.code(), s.message().replace(&id.value, "it"))));
        }
        assert_eq!(told[0], told[1]);
        assert_eq!(told[0][0].0, tonic::Code::NotFound);

        let mut told = Vec::new();
        for name in ["k", "nothing"] {
            use np::{get_object_request::Key as Get, head_object_request::Key as Head};
            let got = server.get_object(&who, get(Get::Name(name.into())));
            let looked = server.head_object(&who, head(Head::Name(name.into())));
            let lookup = np::LookupByNameRequest {
                control: Some(ctrl()),
                namespace_id: Some(ns_to_proto(ns())),
                name: name.into(),
            };
            let found = server.lookup_by_name(&who, lookup).await.unwrap_err();
            let all = [got.await.unwrap_err(), looked.await.unwrap_err(), found];
            told.push(all.map(|s| (s.code(), s.message().replace(name, "it"))));
        }
        assert_eq!(told[0], told[1]);
    }

    /// @lemma I-Acc2. An id counts while a name leads to it. A version that was
    /// replaced is not read, looked at or removed by whoever remembers its id.
    #[tokio::test]
    async fn an_id_is_no_way_in_to_a_version_that_was_replaced() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let who = anon_principal();
        let mut ids = Vec::new();
        for data in ["old", "new"] {
            let put = np::PutObjectRequest {
                control: Some(ctrl()),
                namespace_id: Some(ns_to_proto(ns())),
                name: "k".into(),
                data: data.into(),
            };
            let made = server.put_object(&who, put).await.unwrap();
            ids.push(made.composition_id.unwrap());
        }
        let nameless = gw
            .unnamed_objects(&Requester::unidentified(org()), ns(), None, 9)
            .await
            .unwrap();
        let nameless: Vec<_> = nameless.into_iter().map(|o| comp_to_proto(o.id)).collect();
        assert_eq!(nameless, ids[..1]);

        let read = |id: &kiseki_proto::v1::CompositionId| np::GetObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            range_start: 0,
            range_end: 0,
            key: Some(np::get_object_request::Key::CompositionId(id.clone())),
        };
        let head = |id: &kiseki_proto::v1::CompositionId| np::HeadObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            key: Some(np::head_object_request::Key::CompositionId(id.clone())),
        };
        let remove = |id: &kiseki_proto::v1::CompositionId| np::DeleteObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            composition_id: Some(id.clone()),
        };
        let began = std::time::Instant::now();
        let refused = server.get_object(&who, read(&ids[0])).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::NotFound);
        // As an id of nothing at all, which is waited for.
        assert!(began.elapsed() >= gateway_read_retry_budget());
        let none = comp_to_proto(CompositionId(uuid::Uuid::from_u128(1)));
        let absent = server.get_object(&who, read(&none)).await.unwrap_err();
        let text =
            |s: &Status, id: &kiseki_proto::v1::CompositionId| s.message().replace(&id.value, "it");
        assert_eq!(text(&refused, &ids[0]), text(&absent, &none));
        let refused = server.head_object(&who, head(&ids[0])).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::NotFound);
        let gone = server.delete_object(&who, remove(&ids[0])).await.unwrap();
        assert!(!gone.removed);
        let still = gw
            .unnamed_objects(&Requester::unidentified(org()), ns(), None, 9)
            .await
            .unwrap();
        assert_eq!(still.len(), 1, "the tenant's admin decides over it");

        let now = server.get_object(&who, read(&ids[1])).await.unwrap();
        assert_eq!(now.data, b"new");
        let looked = server.head_object(&who, head(&ids[1])).await.unwrap();
        assert_ne!(looked.last_modified_millis_since_epoch, 0);
        assert_eq!(looked.size, 3);
        let gone = server.delete_object(&who, remove(&ids[1])).await.unwrap();
        assert!(gone.removed);
    }

    /// ADR-059 D1: nobody could reach what is stored without a name.
    #[tokio::test]
    async fn nothing_is_stored_without_a_name() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let who = anon_principal();
        let put = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: String::new(),
            data: b"x".to_vec(),
        };
        let refused = server.put_object(&who, put).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        let init = np::InitMultipartRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: String::new(),
        };
        let refused = server.init_multipart(&who, init).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            gw.list(&Requester::unidentified(org()), ns())
                .await
                .unwrap(),
            []
        );
    }

    /// I-NG19 on multipart (adversary F1): a required tenant's upload
    /// without `workflow_ref` is refused at init, and a completion without
    /// one is refused even when init carried one; nothing is stored.
    #[tokio::test]
    async fn a_required_workflow_ref_gates_multipart() {
        let (gw, server) = make_server();
        let server = server.with_workflow_ref_required(std::iter::once(org()).collect());
        register_namespace(&gw).await;
        let cf = |r: &str| {
            Some(np::ControlFields {
                workflow_ref: r.into(),
                ..ctrl()
            })
        };
        let tagged = "00000000-0000-0000-0000-00000000f00d";
        let init = |r: &str| np::InitMultipartRequest {
            control: cf(r),
            namespace_id: Some(ns_to_proto(ns())),
            name: "mp".into(),
        };
        let err = server
            .init_multipart(&anon_principal(), init(""))
            .await
            .expect_err("init without a required workflow_ref");
        assert!(err.message().contains("workflow_ref_required"), "{err:?}");

        let upload_id = server
            .init_multipart(&anon_principal(), init(tagged))
            .await
            .expect("init with workflow_ref")
            .upload_id;
        server
            .put_part_buffered(
                &anon_principal(),
                np::PutPartHeader {
                    control: cf(tagged),
                    upload_id: upload_id.clone(),
                    part_number: 1,
                },
                b"part".to_vec(),
            )
            .await
            .expect("part");
        let complete = |r: &str| np::CompleteMultipartRequest {
            control: cf(r),
            upload_id: upload_id.clone(),
            parts: vec![],
        };
        let err = server
            .complete_multipart(&anon_principal(), complete(""))
            .await
            .expect_err("completion without a required workflow_ref");
        assert!(err.message().contains("workflow_ref_required"), "{err:?}");
        server
            .complete_multipart(&anon_principal(), complete(tagged))
            .await
            .expect("completion with workflow_ref");
    }

    /// ADR-042 §11.1 (`multipart_upload_signing_key`, gate-1 N4): the
    /// `upload_id` is HMAC-signed and bound to its tenant. An id issued to
    /// tenant A is refused on tenant B's part, completion and abort, and a
    /// raw gateway id (unsigned) is refused outright; the issuing tenant's
    /// own upload completes.
    #[tokio::test]
    async fn an_upload_id_is_bound_to_its_tenant() {
        use kiseki_audit::event::AuditEventType;
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (gw, server) = make_server();
        let server = server.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        register_namespace(&gw).await;
        let tenant_b = OrgId(uuid::Uuid::from_bytes([2; 16]));
        let a = principal_with_san(&format!("spiffe://kiseki/tenant/{}", org().0));
        let b = principal_with_san(&format!("spiffe://kiseki/tenant/{}", tenant_b.0));
        let cf_b = Some(np::ControlFields {
            tenant_id: Some(org_to_proto(tenant_b)),
            ..ctrl()
        });
        let upload_id = server
            .init_multipart(
                &a,
                np::InitMultipartRequest {
                    control: Some(ctrl()),
                    namespace_id: Some(ns_to_proto(ns())),
                    name: "mp".into(),
                },
            )
            .await
            .expect("init")
            .upload_id;
        assert!(
            uuid::Uuid::parse_str(&upload_id).is_err(),
            "the wire upload_id is the raw gateway id"
        );
        // D35, item 2: B's own certificate and tenant, A's namespace.
        let err = server
            .init_multipart(
                &b,
                np::InitMultipartRequest {
                    control: cf_b.clone(),
                    namespace_id: Some(ns_to_proto(ns())),
                    name: "mp".into(),
                },
            )
            .await
            .expect_err("tenant B started an upload in tenant A's namespace");
        assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");

        let part = |cf: Option<np::ControlFields>, id: &str| np::PutPartHeader {
            control: cf,
            upload_id: id.to_owned(),
            part_number: 1,
        };
        let err = server
            .put_part_buffered(&b, part(cf_b.clone(), &upload_id), b"x".to_vec())
            .await
            .expect_err("tenant B added a part to tenant A's upload");
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
        assert_eq!(err.message(), "upload_id refused", "the refusal is opaque");
        let refused = audit.query(&AuditQuery {
            tenant_id: Some(tenant_b),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 10,
            event_type: Some(AuditEventType::AuthFailure),
        });
        assert_eq!(
            refused.len(),
            1,
            "the refused id left no record: {refused:?}"
        );
        let complete = |cf: Option<np::ControlFields>| np::CompleteMultipartRequest {
            control: cf,
            upload_id: upload_id.clone(),
            parts: vec![],
        };
        let err = server
            .complete_multipart(&b, complete(cf_b.clone()))
            .await
            .expect_err("tenant B completed tenant A's upload");
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
        let err = server
            .abort_multipart(
                &b,
                np::AbortMultipartRequest {
                    control: cf_b.clone(),
                    upload_id: upload_id.clone(),
                },
            )
            .await
            .expect_err("tenant B aborted tenant A's upload");
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");

        // Tenant B's certificate claiming tenant A, with A's valid id: the
        // part is refused on the certificate, before the id is consulted.
        let err = server
            .put_part_buffered(&b, part(Some(ctrl()), &upload_id), b"x".to_vec())
            .await
            .expect_err("tenant B's certificate wrote a part as tenant A");
        assert!(
            err.message().contains("san_payload_tenant_mismatch"),
            "{err:?}"
        );

        // An unsigned gateway id is not accepted, even from its tenant.
        let raw = gw
            .start_multipart(&Requester::unidentified(org()), ns(), "obj")
            .await
            .expect("raw upload");
        let err = server
            .put_part_buffered(&a, part(Some(ctrl()), &raw.id), b"x".to_vec())
            .await
            .expect_err("an unsigned upload_id was accepted");
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");

        server
            .put_part_buffered(&a, part(Some(ctrl()), &upload_id), b"x".to_vec())
            .await
            .expect("the issuing tenant's part");
        server
            .complete_multipart(&a, complete(Some(ctrl())))
            .await
            .expect("the issuing tenant completes");
    }

    /// I-NG19 counting (adversary F2, F3): a write that fails is not
    /// counted, and a write a peer proxied here was counted at its origin.
    #[tokio::test]
    async fn only_accepted_origin_writes_are_counted_unattributed() {
        let counter = prometheus::IntCounterVec::new(
            prometheus::Opts::new("t_unattributed2", "t"),
            &["tenant"],
        )
        .expect("counter");
        let (gw, server) = make_server();
        let server = server.with_unattributed_writes_counter(counter.clone());
        let put = |forwarded: Option<u64>| np::PutObjectRequest {
            control: Some(np::ControlFields {
                forwarded_from_node: forwarded,
                ..ctrl()
            }),
            namespace_id: Some(ns_to_proto(ns())),
            name: "forwarded".into(),
            data: b"y".to_vec(),
        };
        let tenant = org().0.to_string();
        // Namespace not registered yet: the write fails, so no count.
        let _ = server
            .put_object(&anon_principal(), put(None))
            .await
            .expect_err("unregistered namespace");
        assert_eq!(counter.with_label_values(&[tenant.as_str()]).get(), 0);
        register_namespace(&gw).await;
        server
            .put_object(&anon_principal(), put(Some(7)))
            .await
            .expect("proxied write");
        assert_eq!(
            counter.with_label_values(&[tenant.as_str()]).get(),
            0,
            "a proxied write was counted twice"
        );
        server
            .put_object(&anon_principal(), put(None))
            .await
            .expect("origin write");
        assert_eq!(counter.with_label_values(&[tenant.as_str()]).get(), 1);
    }

    /// I-NG19 default policy: a write without `workflow_ref` proceeds and
    /// is counted as unattributed (`kiseki_native_writes_unattributed_total
    /// {tenant}`); a write carrying one is not counted.
    #[tokio::test]
    async fn an_unattributed_write_is_counted_by_default() {
        let counter = prometheus::IntCounterVec::new(
            prometheus::Opts::new("t_unattributed", "t"),
            &["tenant"],
        )
        .expect("counter");
        let (gw, server) = make_server();
        let server = server.with_unattributed_writes_counter(counter.clone());
        register_namespace(&gw).await;
        let put = |name: &str, workflow_ref: &str| np::PutObjectRequest {
            control: Some(np::ControlFields {
                workflow_ref: workflow_ref.into(),
                ..ctrl()
            }),
            namespace_id: Some(ns_to_proto(ns())),
            name: name.into(),
            data: b"y".to_vec(),
        };
        server
            .put_object(&anon_principal(), put("bare", ""))
            .await
            .expect("the default policy accepts an unattributed write");
        server
            .put_object(
                &anon_principal(),
                put("tagged", "00000000-0000-0000-0000-00000000f00d"),
            )
            .await
            .expect("tagged");
        let tenant = org().0.to_string();
        assert_eq!(counter.with_label_values(&[tenant.as_str()]).get(), 1);
    }

    /// I-T1: tenant B, with a certificate that matches its own payload
    /// tenant, cannot write into tenant A's namespace by `put_object`.
    #[tokio::test]
    async fn a_tenant_cannot_write_into_another_tenants_namespace() {
        let (gw, server) = make_server();
        register_namespace(&gw).await; // owned by org()
        let tenant_b = OrgId(uuid::Uuid::from_bytes([2; 16]));
        let b = principal_with_san(&format!("spiffe://kiseki/tenant/{}", tenant_b.0));
        let cf_b = np::ControlFields {
            tenant_id: Some(org_to_proto(tenant_b)),
            ..ctrl()
        };
        let err = server
            .put_object(
                &b,
                np::PutObjectRequest {
                    control: Some(cf_b.clone()),
                    namespace_id: Some(ns_to_proto(ns())),
                    name: "intruder".into(),
                    data: b"y".to_vec(),
                },
            )
            .await
            .expect_err("tenant B wrote into tenant A's namespace");
        // NOT_FOUND with the same message as a namespace that does not
        // exist, so the refusal does not tell the two apart.
        assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
        let missing = NamespaceId(uuid::Uuid::from_bytes([9; 16]));
        let absent = server
            .put_object(
                &b,
                np::PutObjectRequest {
                    control: Some(cf_b.clone()),
                    namespace_id: Some(ns_to_proto(missing)),
                    name: "intruder".into(),
                    data: b"y".to_vec(),
                },
            )
            .await
            .expect_err("a write to a missing namespace succeeded");
        assert_eq!(absent.code(), tonic::Code::NotFound, "{absent:?}");
        assert_eq!(
            err.message().replace(&ns().0.to_string(), "<ns>"),
            absent.message().replace(&missing.0.to_string(), "<ns>"),
            "the cross-tenant refusal is distinguishable from a missing namespace"
        );
        // Multipart init is not covered: `GatewayOps::start_multipart`
        // takes no tenant (D35, owed).
    }

    /// I-T1: tenant B, with a certificate that matches its own payload
    /// tenant, cannot read tenant A's object by its composition id. The
    /// verified `is_same_tenant_u128` decides the ownership check, which
    /// refuses before any key work.
    #[tokio::test]
    async fn a_tenant_cannot_read_another_tenants_object() {
        let (gw, server) = make_server();
        register_namespace(&gw).await; // owned by org()
        let a = principal_with_san(&format!("spiffe://kiseki/tenant/{}", org().0));
        let put = server
            .put_object(
                &a,
                np::PutObjectRequest {
                    control: Some(ctrl()),
                    namespace_id: Some(ns_to_proto(ns())),
                    name: "secret".into(),
                    data: b"tenant A only".to_vec(),
                },
            )
            .await
            .expect("tenant A writes");
        let tenant_b = OrgId(uuid::Uuid::from_bytes([2; 16]));
        let b = principal_with_san(&format!("spiffe://kiseki/tenant/{}", tenant_b.0));
        let get = |control| np::GetObjectRequest {
            control: Some(control),
            namespace_id: Some(ns_to_proto(ns())),
            range_start: 0,
            range_end: 0,
            key: Some(np::get_object_request::Key::CompositionId(
                put.composition_id.clone().unwrap(),
            )),
        };
        let cf_b = np::ControlFields {
            tenant_id: Some(org_to_proto(tenant_b)),
            ..ctrl()
        };
        // A reads first: the chunk's plaintext is now in the decrypt cache,
        // keyed by chunk id alone, so the ownership check is the only
        // barrier left between B and it.
        let own = server
            .get_object(&a, get(ctrl()))
            .await
            .expect("tenant A reads its own object");
        assert_eq!(own.data, b"tenant A only");
        match server.get_object(&b, get(cf_b)).await {
            Ok(resp) => panic!(
                "tenant B read tenant A's object: {:?}",
                String::from_utf8_lossy(&resp.data)
            ),
            // As one that is not there.
            Err(e) => assert_eq!(e.code(), tonic::Code::NotFound, "{e:?}"),
        }
    }

    #[tokio::test]
    async fn put_object_accepts_when_san_tenant_matches_payload() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let principal = principal_with_san(&format!("spiffe://kiseki/tenant/{}", org().0));
        let req = np::PutObjectRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "x".into(),
            data: b"y".to_vec(),
        };
        let resp = server.put_object(&principal, req).await.unwrap();
        assert!(resp.composition_id.is_some());
    }

    #[tokio::test]
    async fn lookup_by_name_missing_returns_not_found() {
        let (gw, server) = make_server();
        register_namespace(&gw).await;
        let lookup = np::LookupByNameRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            name: "nope".into(),
        };
        let err = server
            .lookup_by_name(&anon_principal(), lookup)
            .await
            .expect_err("missing");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn get_topology_increments_with_replace() {
        let (_gw, server) = make_server();
        let req = np::GetTopologyRequest {
            known_topology_version: 0,
            tenant_id: Some(org_to_proto(org())),
        };
        let resp = server.get_topology(&anon_principal(), req).await.unwrap();
        assert_eq!(resp.topology_version, 0);

        server.topology().replace(TopologySnapshot {
            nodes: vec![np::NodeInfo {
                node_id: 1,
                data_addr: "127.0.0.1:9100".into(),
                state: np::NodeState::Active as i32,
                bindings: Vec::new(),
            }],
            shards_by_tenant: std::collections::HashMap::new(),
        });
        let req2 = np::GetTopologyRequest {
            known_topology_version: 0,
            tenant_id: Some(org_to_proto(org())),
        };
        let resp2 = server.get_topology(&anon_principal(), req2).await.unwrap();
        assert_eq!(resp2.topology_version, 1);
        assert_eq!(resp2.nodes.len(), 1);
    }

    #[tokio::test]
    async fn get_topology_304_when_version_matches() {
        let (_gw, server) = make_server();
        server.topology().replace(TopologySnapshot {
            nodes: vec![np::NodeInfo {
                node_id: 1,
                data_addr: "127.0.0.1:9100".into(),
                state: np::NodeState::Active as i32,
                bindings: Vec::new(),
            }],
            shards_by_tenant: std::collections::HashMap::new(),
        });
        let resp = server
            .get_topology(
                &anon_principal(),
                np::GetTopologyRequest {
                    known_topology_version: 1,
                    tenant_id: Some(org_to_proto(org())),
                },
            )
            .await
            .unwrap();
        // 304-equivalent: same version, empty payload.
        assert_eq!(resp.topology_version, 1);
        assert_eq!(resp.nodes, [] as [kiseki_proto::v1::native::NodeInfo; 0]);
        assert_eq!(
            resp.shards,
            [] as [kiseki_proto::v1::native::ShardLeadership; 0]
        );
    }

    /// I-NG23: a granted acquire and a release each leave one
    /// `NativeLease` record on the tenant's shard; an acquire answered
    /// `Held` and a failed release leave none. Renewals are not audited.
    #[tokio::test]
    async fn lease_grant_and_release_are_audited() {
        use kiseki_audit::event::AuditEventType;
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (_gw, server) = make_server();
        let server = server.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        let acquire = || np::AcquireLeaseRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            inode: 7,
            mode: np::LeaseMode::Write as i32,
            requested_ttl_ms: 30_000,
        };
        let granted = server
            .acquire_lease(&anon_principal(), acquire())
            .await
            .unwrap();
        let Some(np::acquire_lease_response::Outcome::Grant(g)) = granted.outcome else {
            panic!("first acquire is granted");
        };
        let held = server
            .acquire_lease(&anon_principal(), acquire())
            .await
            .unwrap();
        assert!(matches!(
            held.outcome,
            Some(np::acquire_lease_response::Outcome::Held(_))
        ));
        server
            .renew_lease(
                &anon_principal(),
                np::RenewLeaseRequest {
                    control: Some(ctrl()),
                    lease_id: g.lease_id.clone(),
                    ttl_ms: 30_000,
                },
            )
            .await
            .unwrap();
        server
            .release_lease(
                &anon_principal(),
                np::ReleaseLeaseRequest {
                    control: Some(ctrl()),
                    lease_id: g.lease_id.clone(),
                },
            )
            .await
            .unwrap();
        assert!(server
            .release_lease(
                &anon_principal(),
                np::ReleaseLeaseRequest {
                    control: Some(ctrl()),
                    lease_id: g.lease_id.clone(),
                },
            )
            .await
            .is_err());
        let tenant = org_from_proto(ctrl().tenant_id.as_ref()).unwrap();
        let events = audit.query(&AuditQuery {
            tenant_id: Some(tenant),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: Some(AuditEventType::NativeLease),
        });
        let lease = uuid::Uuid::from_slice(&g.lease_id).unwrap();
        let lines: Vec<&str> = events.iter().map(|e| e.description.as_str()).collect();
        assert_eq!(
            lines.len(),
            8,
            "a request and an outcome per call: {lines:?}"
        );
        assert!(lines[0].starts_with("AcquireLease requested") && lines[0].contains("inode 7"));
        assert!(
            lines[1].starts_with("AcquireLease granted") && lines[1].contains(&lease.to_string())
        );
        assert!(lines[2].starts_with("AcquireLease requested"));
        assert!(lines[3].starts_with("AcquireLease refused: inode 7 held"));
        assert_eq!(lines[4], format!("ReleaseLease requested: lease {lease}"));
        assert_eq!(lines[5], format!("ReleaseLease released: lease {lease}"));
        assert_eq!(lines[6], format!("ReleaseLease requested: lease {lease}"));
        assert_eq!(
            lines[7],
            format!("ReleaseLease refused: lease {lease} not found")
        );
    }

    use kiseki_audit::testing::RefusingAudit;

    /// D29d(d), route (a), for I-NG23: a lease the audit log cannot record
    /// is not granted, so the inode stays free for the next caller.
    #[tokio::test]
    async fn a_lease_the_audit_log_cannot_record_is_not_granted() {
        use kiseki_audit::store::AuditOps;
        let (_gw, server) = make_server();
        let refusing =
            server.with_audit(Arc::new(RefusingAudit) as Arc<dyn AuditOps + Send + Sync>);
        let acquire = || np::AcquireLeaseRequest {
            control: Some(ctrl()),
            namespace_id: Some(ns_to_proto(ns())),
            inode: 9,
            mode: np::LeaseMode::Write as i32,
            requested_ttl_ms: 30_000,
        };
        let err = refusing
            .acquire_lease(&anon_principal(), acquire())
            .await
            .expect_err("refused");
        assert_eq!(err.code(), tonic::Code::Unavailable);
        let unaudited = refusing.with_audit_cleared();
        let again = unaudited
            .acquire_lease(&anon_principal(), acquire())
            .await
            .expect("acquire");
        assert!(
            matches!(
                again.outcome,
                Some(np::acquire_lease_response::Outcome::Grant(_))
            ),
            "the unrecorded lease was granted: {again:?}"
        );
    }

    #[tokio::test]
    async fn acquire_lease_grants_then_held() {
        let (_gw, server) = make_server();
        let cf = ctrl;
        let acq = server
            .acquire_lease(
                &anon_principal(),
                np::AcquireLeaseRequest {
                    control: Some(cf()),
                    namespace_id: Some(ns_to_proto(ns())),
                    inode: 100,
                    mode: np::LeaseMode::Write as i32,
                    requested_ttl_ms: 30_000,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            acq.outcome.as_ref().unwrap(),
            np::acquire_lease_response::Outcome::Grant(_)
        ));
        // Second acquire on same (ns, inode) -> Held.
        let acq2 = server
            .acquire_lease(
                &anon_principal(),
                np::AcquireLeaseRequest {
                    control: Some(cf()),
                    namespace_id: Some(ns_to_proto(ns())),
                    inode: 100,
                    mode: np::LeaseMode::Write as i32,
                    requested_ttl_ms: 30_000,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            acq2.outcome.as_ref().unwrap(),
            np::acquire_lease_response::Outcome::Held(_)
        ));
    }

    #[tokio::test]
    async fn batch_fetch_dek_rejects_oversized_batch() {
        let (_gw, server) = make_server();
        let tickets = vec![vec![0u8; 100]; MAX_BATCH_DEK_TICKETS + 1];
        let err = server
            .batch_fetch_dek(
                &anon_principal(),
                np::BatchFetchDekRequest {
                    control: Some(ctrl()),
                    dek_fetch_tickets: tickets,
                },
            )
            .await
            .expect_err("batch too large");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("batch_too_large"));
    }

    #[tokio::test]
    async fn put_object_rejects_short_idempotency_key() {
        let (_gw, server) = make_server();
        let req = np::PutObjectRequest {
            control: Some(np::ControlFields {
                tenant_id: Some(org_to_proto(org())),
                idempotency_key: Vec::new(), // 0 bytes -> reject
                workflow_ref: String::new(),
                cache_hint: None,
                conditional: None,
                forwarded_from_node: None,
            }),
            namespace_id: Some(ns_to_proto(ns())),
            name: "x".into(),
            data: b"y".to_vec(),
        };
        let err = server
            .put_object(&anon_principal(), req)
            .await
            .expect_err("idempotency key too short");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }
}
