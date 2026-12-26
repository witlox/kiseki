//! `TenantKeyStoreService` (GH #332): the keyserver's delivery of
//! Internal-mode tenant keys to storage nodes.
//!
//! Served only by `kiseki-keyserver`, only over TLS that requires a
//! client certificate. Key delivery (`Ensure`, `Fetch`) requires a
//! `fabric` (storage node) certificate. Crypto-shred (D26a) never admits
//! one: `ShredTenantKeys` admits only the tenant's own certificate, and a
//! cluster admin shreds only through the break-glass RPCs
//! ([`crate::break_glass`]). Every other certificate gets
//! `PERMISSION_DENIED`.

use std::future::Future;
use std::sync::Arc;

use kiseki_audit::{audit_text, AuditText, Principal, Typed};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1::tenant_key_store_service_server::TenantKeyStoreService;
use kiseki_proto::v1::{
    ExecuteTenantShredResponse, ProposeTenantShredRequest, ProposeTenantShredResponse,
    RespondTenantShredRequest, ShredTenantKeysResponse, TenantKek, TenantKeysRequest,
    TenantKeysResponse, TenantShredRequestRef, TenantShredStepResponse,
};
use kiseki_transport::roles::ROLE_FABRIC;
use tonic::{Request, Response, Status};

use crate::break_glass::{BreakGlassShred, TenantResponse};
use crate::error::KeyManagerError;
use crate::key_audit::{audited, recorded_after, InFlight, KeyAction, KeyAudit, KeyEventKind};
use crate::tenant_keys::{TenantKeyGroup, TenantKeys};

/// D26a's default objection window: 24 hours.
pub const DEFAULT_SHRED_WINDOW: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// gRPC handler over one member of the tenant key group.
pub struct TenantKeyStoreGrpc {
    group: Arc<TenantKeyGroup>,
    audit: Arc<dyn KeyAudit>,
    in_flight: InFlight,
    shred_window: std::time::Duration,
}

impl TenantKeyStoreGrpc {
    /// Serve `group`, with D26a's default 24 h objection window. Must be
    /// served with TLS that requires a client certificate. Every shred and
    /// break-glass step is recorded in `audit` before it runs (I-A7), except
    /// a tenant's objection, which is recorded after.
    #[must_use]
    pub fn new(group: Arc<TenantKeyGroup>, audit: Arc<dyn KeyAudit>) -> Self {
        Self {
            group,
            audit,
            in_flight: InFlight::default(),
            shred_window: DEFAULT_SHRED_WINDOW,
        }
    }

    /// The objection window fixed on each new break-glass request.
    #[must_use]
    pub fn with_shred_window(mut self, window: std::time::Duration) -> Self {
        self.shred_window = window;
        self
    }

    /// Record and run one step of a tenant's key destruction. A follower
    /// refuses first and records nothing: its write would be refused, so
    /// nothing is attempted.
    async fn destroy<T, Fut>(
        &self,
        tenant: OrgId,
        caller: &Caller,
        what: AuditText,
        effect: impl FnOnce(Arc<TenantKeyGroup>) -> Fut + Send + 'static,
        applied: impl FnOnce(&T) -> AuditText + Send + 'static,
    ) -> Result<T, Status>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, KeyManagerError>> + Send + 'static,
    {
        if !self.group.is_leader().await {
            return Err(crate::grpc::not_leader());
        }
        let action = self.destruction(tenant, caller, caller.slot.clone(), what)?;
        let group = self.group.clone();
        let effect = move || async move { effect(group).await.map_err(|e| to_status(&e)) };
        audited(self.audit.clone(), action, effect, applied).await
    }

    /// # Errors
    /// `RESOURCE_EXHAUSTED` while `slot` is taken.
    fn destruction(
        &self,
        tenant: OrgId,
        caller: &Caller,
        slot: String,
        what: AuditText,
    ) -> Result<KeyAction, Status> {
        Ok(KeyAction {
            kind: KeyEventKind::Destruction,
            tenant: Some(tenant),
            actor: caller.actor.clone(),
            what,
            slot: Some(self.in_flight.enter(slot)?),
        })
    }

    /// The committed break-glass request `id`. Looked up before a step on
    /// it is recorded: the request says whose trail the record belongs in,
    /// and a step on a request that does not exist is refused unrecorded.
    async fn request_of(&self, id: u64) -> Result<BreakGlassShred, Status> {
        if !self.group.is_leader().await {
            return Err(crate::grpc::not_leader());
        }
        self.group
            .committed_shred_request(id)
            .await
            .map_err(|e| to_status(&e))
    }

    /// The tenant's answer to request `id`. An acknowledgement lets the
    /// shred run, so it is recorded first. An objection only prevents it,
    /// so it takes effect whether or not it can be recorded: otherwise an
    /// audit outage would let the objection window close on a tenant that
    /// had tried to object.
    async fn respond(
        &self,
        tenant: OrgId,
        caller: &Caller,
        id: u64,
        response: TenantResponse,
    ) -> Result<(), Status> {
        if OrgId(self.request_of(id).await?.tenant) != tenant {
            return Err(Status::failed_precondition(format!(
                "shred request {id} is not for this tenant"
            )));
        }
        match response {
            TenantResponse::Acknowledged => {
                self.destroy(
                    tenant,
                    caller,
                    audit_text!["acknowledge break-glass crypto-shred request ", id],
                    move |g| async move { g.respond_shred(id, tenant, response).await },
                    |()| "applied".into(),
                )
                .await
            }
            TenantResponse::Objected => {
                let group = self.group.clone();
                // Its own place: a shred or an acknowledgement still in
                // progress does not hold an objection up.
                let action = self.destruction(
                    tenant,
                    caller,
                    format!("objection/{}", tenant.0),
                    audit_text!["object to break-glass crypto-shred request ", id],
                )?;
                recorded_after(
                    self.audit.clone(),
                    action,
                    move || async move {
                        group
                            .respond_shred(id, tenant, response)
                            .await
                            .map_err(|e| to_status(&e))
                    },
                    |()| "applied".into(),
                )
                .await
            }
        }
    }
}

/// Who asked: the name in the record, and whose place in [`InFlight`] the
/// operation takes. A tenant's admins share one place.
struct Caller {
    actor: AuditText,
    slot: String,
}

fn leaf_cert<R>(request: &Request<R>) -> Result<Vec<u8>, Status> {
    request
        .peer_certs()
        .and_then(|c| c.first().map(|l| l.as_ref().to_vec()))
        .ok_or_else(|| Status::unauthenticated("a client certificate is required"))
}

/// D26a: a cluster admin's identity (`CN=…`), else `PERMISSION_DENIED`.
fn require_admin<R>(request: &Request<R>) -> Result<Caller, Status> {
    let actor = kiseki_transport::roles::admin_person(&leaf_cert(request)?).ok_or_else(|| {
        Status::permission_denied(
            "break-glass shred steps need a cluster admin's own certificate (OU=admin, a name, \
             and no SPIFFE URI)",
        )
    })?;
    Ok(Caller {
        slot: actor.clone(),
        actor: audit_text![Principal(&actor)],
    })
}

/// D26a-ii: the tenant whose admin the caller's certificate is, and that
/// admin's name for the record, else `PERMISSION_DENIED`. A workload
/// certificate of the tenant (its SAN without `OU=tenant-admin`) does not
/// qualify.
fn require_tenant_admin<R>(request: &Request<R>) -> Result<(OrgId, Caller), Status> {
    let cert = leaf_cert(request)?;
    let tenant = kiseki_transport::roles::tenant_admin_identity(&cert).ok_or_else(|| {
        Status::permission_denied(
            "this step needs the tenant admin's certificate (one spiffe://kiseki/tenant/<uuid> \
             SAN and OU=tenant-admin); a workload certificate may not",
        )
    })?;
    let name = kiseki_transport::roles::subject_cn(&cert).unwrap_or_default();
    let caller = Caller {
        actor: audit_text!["tenant admin CN=", Principal(&name)],
        slot: format!("tenant/{}", tenant.0),
    };
    Ok((tenant, caller))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn require_fabric<R>(request: &Request<R>) -> Result<(), Status> {
    let leaf = request
        .peer_certs()
        .and_then(|c| c.first().cloned())
        .ok_or_else(|| Status::unauthenticated("a client certificate is required"))?;
    if kiseki_transport::roles::cluster_role_id(leaf.as_ref(), ROLE_FABRIC).is_some() {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "tenant keys are delivered to storage-node (fabric) certificates only",
        ))
    }
}

fn tenant_of(req: &TenantKeysRequest) -> Result<OrgId, Status> {
    let raw = req
        .tenant_id
        .as_ref()
        .map(|t| t.value.as_str())
        .ok_or_else(|| Status::invalid_argument("tenant_id is required"))?;
    uuid::Uuid::parse_str(raw)
        .map(OrgId)
        .map_err(|_| Status::invalid_argument("tenant_id is not a UUID"))
}

fn to_status(e: &KeyManagerError) -> Status {
    match e {
        KeyManagerError::TenantNotFound => Status::not_found(e.to_string()),
        KeyManagerError::TenantShredded | KeyManagerError::ShredRefused(_) => {
            Status::failed_precondition(e.to_string())
        }
        KeyManagerError::Unavailable => Status::unavailable(e.to_string()),
        _ => Status::internal(e.to_string()),
    }
}

fn to_response(keys: &TenantKeys) -> TenantKeysResponse {
    TenantKeysResponse {
        keks: keys
            .keks()
            .map(|(epoch, k)| TenantKek {
                epoch,
                key_material: k.to_vec(),
            })
            .collect(),
        wrapped_root: keys.wrapped_root().to_vec(),
    }
}

#[tonic::async_trait]
impl TenantKeyStoreService for TenantKeyStoreGrpc {
    async fn ensure_tenant_keys(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<Response<TenantKeysResponse>, Status> {
        require_fabric(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        let keys = self.group.ensure(tenant).await.map_err(|e| to_status(&e))?;
        Ok(Response::new(to_response(&keys)))
    }

    async fn fetch_tenant_keys(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<Response<TenantKeysResponse>, Status> {
        require_fabric(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        let keys = self
            .group
            .committed(tenant)
            .await
            .map_err(|e| to_status(&e))?;
        Ok(Response::new(to_response(&keys)))
    }

    async fn shred_tenant_keys(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<Response<ShredTenantKeysResponse>, Status> {
        // D26a: the tenant shreds itself, through its admin (D26a-ii). A
        // storage node, a cluster admin, another tenant or the tenant's own
        // workload may not; a cluster admin uses the break-glass RPCs.
        let (own, caller) = require_tenant_admin(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        if own != tenant {
            return Err(Status::permission_denied(
                "a tenant certificate may shred only its own tenant",
            ));
        }
        self.destroy(
            tenant,
            &caller,
            "crypto-shred by the tenant".into(),
            move |g| async move { g.shred(tenant).await },
            |()| "applied".into(),
        )
        .await?;
        Ok(Response::new(ShredTenantKeysResponse {}))
    }

    async fn propose_tenant_shred(
        &self,
        request: Request<ProposeTenantShredRequest>,
    ) -> Result<Response<ProposeTenantShredResponse>, Status> {
        let admin = require_admin(&request)?;
        let req = request.get_ref();
        let tenant = tenant_of(&TenantKeysRequest {
            tenant_id: req.tenant_id.clone(),
        })?;
        if req.reason.trim().is_empty() {
            return Err(Status::invalid_argument(
                "a break-glass shred needs a reason",
            ));
        }
        let window_ms = u64::try_from(self.shred_window.as_millis()).unwrap_or(u64::MAX);
        let (reason, proposer) = (req.reason.clone(), admin.actor.as_str().to_owned());
        let id = self
            .destroy(
                tenant,
                &admin,
                audit_text![
                    "propose a break-glass crypto-shred (",
                    Typed(&req.reason),
                    ")"
                ],
                move |g| async move {
                    g.propose_shred(tenant, reason, proposer, now_ms(), window_ms)
                        .await
                },
                |id| audit_text!["applied, request ", id],
            )
            .await?;
        Ok(Response::new(ProposeTenantShredResponse {
            request_id: id,
            window_seconds: self.shred_window.as_secs(),
        }))
    }

    async fn approve_tenant_shred(
        &self,
        request: Request<TenantShredRequestRef>,
    ) -> Result<Response<TenantShredStepResponse>, Status> {
        let admin = require_admin(&request)?;
        let id = request.get_ref().request_id;
        let tenant = OrgId(self.request_of(id).await?.tenant);
        let approver = admin.actor.as_str().to_owned();
        self.destroy(
            tenant,
            &admin,
            audit_text!["approve break-glass crypto-shred request ", id],
            move |g| async move { g.approve_shred(id, approver).await },
            |()| "applied".into(),
        )
        .await?;
        Ok(Response::new(TenantShredStepResponse {}))
    }

    async fn respond_tenant_shred(
        &self,
        request: Request<RespondTenantShredRequest>,
    ) -> Result<Response<TenantShredStepResponse>, Status> {
        let (tenant, caller) = require_tenant_admin(&request)?;
        let req = request.get_ref();
        let response = if req.acknowledge {
            TenantResponse::Acknowledged
        } else {
            TenantResponse::Objected
        };
        self.respond(tenant, &caller, req.request_id, response)
            .await?;
        Ok(Response::new(TenantShredStepResponse {}))
    }

    async fn execute_tenant_shred(
        &self,
        request: Request<TenantShredRequestRef>,
    ) -> Result<Response<ExecuteTenantShredResponse>, Status> {
        let admin = require_admin(&request)?;
        let id = request.get_ref().request_id;
        let tenant = OrgId(self.request_of(id).await?.tenant);
        let acknowledged = self
            .destroy(
                tenant,
                &admin,
                audit_text!["run break-glass crypto-shred request ", id],
                move |g| async move { g.execute_shred(id, now_ms()).await },
                |acknowledged: &bool| {
                    if *acknowledged {
                        "applied".into()
                    } else {
                        "applied, force override (no tenant answer)".into()
                    }
                },
            )
            .await?;
        Ok(Response::new(ExecuteTenantShredResponse { acknowledged }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key_audit::KeyRecord;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Trail {
        down: AtomicBool,
        seen: Mutex<Vec<KeyRecord>>,
    }

    #[tonic::async_trait]
    impl KeyAudit for Trail {
        async fn commit(&self, r: &KeyRecord) -> Result<(), String> {
            if self.down.load(Ordering::SeqCst) {
                return Err("no quorum".into());
            }
            self.seen.lock().unwrap().push(r.clone());
            Ok(())
        }
    }

    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

    fn caller() -> Caller {
        Caller {
            actor: "tenant admin CN=t".into(),
            slot: "tenant/7".into(),
        }
    }

    /// A one-member group holding `TENANT`'s keys, and break-glass request
    /// 1 for them, approved and past its window: it runs unless answered.
    async fn with_a_request() -> (TenantKeyStoreGrpc, Arc<Trail>) {
        let group = TenantKeyGroup::start(1, &BTreeMap::new(), None, None, None)
            .await
            .unwrap();
        group.ensure(TENANT).await.unwrap();
        let id = group
            .propose_shred(TENANT, "r".into(), "CN=alice".into(), 0, 0)
            .await
            .unwrap();
        assert_eq!(id, 1);
        group.approve_shred(1, "CN=bob".into()).await.unwrap();
        let trail = Arc::new(Trail::default());
        (
            TenantKeyStoreGrpc::new(Arc::new(group), trail.clone()),
            trail,
        )
    }

    /// D26a: an objection ends the request. An audit outage must not turn
    /// it into the silence that lets the shred run.
    #[tokio::test]
    async fn an_objection_stands_though_the_audit_log_is_down() {
        let (grpc, trail) = with_a_request().await;
        trail.down.store(true, Ordering::SeqCst);
        grpc.respond(TENANT, &caller(), 1, TenantResponse::Objected)
            .await
            .expect("an objection needs no record to stand");
        let err = grpc.group.execute_shred(1, u64::MAX).await.unwrap_err();
        assert!(err.to_string().contains("objected"), "{err}");
        grpc.group.fetch(TENANT).await.expect("the keys are gone");
    }

    #[tokio::test]
    async fn an_objection_is_recorded_once_it_stands() {
        let (grpc, trail) = with_a_request().await;
        grpc.respond(TENANT, &caller(), 1, TenantResponse::Objected)
            .await
            .unwrap();
        let seen = trail.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].tenant, Some(TENANT));
        assert_eq!(seen[0].actor, "tenant admin CN=t");
        assert_eq!(
            seen[0].description,
            "applied: object to break-glass crypto-shred request 1"
        );
    }

    /// An acknowledgement lets the shred run at once, so it does need its
    /// record first.
    #[tokio::test]
    async fn an_acknowledgement_that_cannot_be_recorded_is_refused() {
        let (grpc, trail) = with_a_request().await;
        trail.down.store(true, Ordering::SeqCst);
        let err = grpc
            .respond(TENANT, &caller(), 1, TenantResponse::Acknowledged)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        let req = grpc.group.shred_request(1).await.unwrap();
        assert_eq!(req.response, None);
    }

    /// The trail a step's record goes in comes from its request, so a step
    /// on a request this member cannot find is refused, not recorded in
    /// the system's trail.
    #[tokio::test]
    async fn a_step_on_an_unknown_or_foreign_request_records_nothing() {
        let (grpc, trail) = with_a_request().await;
        let other = OrgId(uuid::Uuid::from_u128(8));
        for (tenant, id) in [(TENANT, 99), (other, 1)] {
            let err = grpc
                .respond(tenant, &caller(), id, TenantResponse::Objected)
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        }
        assert_eq!(
            grpc.request_of(99).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    /// One tenant's operation in progress holds up no other tenant's, nor
    /// its own objection.
    #[tokio::test]
    async fn a_second_operation_waits_its_turn_but_an_objection_does_not() {
        let (grpc, trail) = with_a_request().await;
        let _busy = grpc.in_flight.enter(caller().slot).unwrap();
        let err = grpc
            .respond(TENANT, &caller(), 1, TenantResponse::Acknowledged)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        assert!(trail.seen.lock().unwrap().is_empty());
        grpc.respond(TENANT, &caller(), 1, TenantResponse::Objected)
            .await
            .expect("an objection has its own place");
    }

    /// A member that does not lead refuses before it records.
    #[tokio::test]
    async fn a_follower_refuses_a_shred_and_records_nothing() {
        let group = TenantKeyGroup::start(1, &BTreeMap::new(), None, None, None)
            .await
            .unwrap();
        let trail = Arc::new(Trail::default());
        let grpc = TenantKeyStoreGrpc::new(Arc::new(group.led_by_another()), trail.clone());
        let err = grpc
            .destroy(
                TENANT,
                &caller(),
                "shred".into(),
                |g| async move { g.shred(TENANT).await },
                |()| "applied".into(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.message(), crate::grpc::NOT_LEADER);
        // The steps on a request look it up first.
        let err = grpc.request_of(1).await.unwrap_err();
        assert_eq!(err.message(), crate::grpc::NOT_LEADER);
        assert!(trail.seen.lock().unwrap().is_empty());
    }
}
