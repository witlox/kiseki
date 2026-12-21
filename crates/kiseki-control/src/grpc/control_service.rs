//! gRPC `ControlService` implementation.
//!
//! Wraps in-memory control-plane stores. Maps domain errors to `tonic::Status`.

use std::sync::Arc;

use kiseki_common::tenancy::{ComplianceTag, DedupPolicy, Quota};
use kiseki_proto::v1::control_service_server::ControlService;
use kiseki_proto::v1::{self as pb};
use tonic::{Request, Response, Status};

use crate::error::ControlError;
use crate::federation::{FederationRegistry, Peer};
use crate::flavor;
use crate::iam;
use crate::maintenance::MaintenanceState;
use crate::namespace::{Namespace, NamespaceStore};
use crate::retention::RetentionStore;
use crate::tenant::{Organization, Project, TenantStore, Workload};
use kiseki_common::locks::LockOrDie;

/// gRPC handler wrapping the control-plane stores.
pub struct ControlGrpc {
    tenants: Arc<TenantStore>,
    namespaces: Arc<NamespaceStore>,
    retention: RetentionStore,
    federation: FederationRegistry,
    maintenance: MaintenanceState,
    access_requests: std::sync::Mutex<std::collections::HashMap<String, iam::AccessRequest>>,
    /// D28e: where holds are recorded durably. `None` refuses holds.
    hold_registry: Option<Arc<dyn crate::retention::RetentionHoldRegistry>>,
    /// I-A7: commits policy-change records. Without one, the audited
    /// actions refuse (ADR-057 §3).
    audit: Option<Arc<dyn crate::control_audit::ControlAuditRecorder>>,
}

impl ControlGrpc {
    /// Create a new gRPC handler with a freshly-constructed namespace store.
    #[must_use]
    pub fn new(tenants: Arc<TenantStore>) -> Self {
        Self::with_namespaces(tenants, Arc::new(NamespaceStore::new()))
    }

    /// Create a new gRPC handler sharing an existing namespace store.
    ///
    /// The admin web UI clones the same `Arc<NamespaceStore>` so the
    /// Tenants dashboard tab and `kiseki-client namespaces list` see
    /// the same data that `CreateNamespace` writes go to.
    #[must_use]
    pub fn with_namespaces(tenants: Arc<TenantStore>, namespaces: Arc<NamespaceStore>) -> Self {
        Self {
            tenants,
            namespaces,
            retention: RetentionStore::new(),
            federation: FederationRegistry::new(),
            maintenance: MaintenanceState::new(),
            access_requests: std::sync::Mutex::new(std::collections::HashMap::new()),
            hold_registry: None,
            audit: None,
        }
    }

    /// D28e: record retention holds in `registry` (the control-plane Raft).
    #[must_use]
    pub fn with_hold_registry(
        mut self,
        registry: Arc<dyn crate::retention::RetentionHoldRegistry>,
    ) -> Self {
        self.hold_registry = Some(registry);
        self
    }

    /// I-A7: record policy changes through `recorder` (the replicated
    /// audit log's committed append, in the server).
    #[must_use]
    pub fn with_audit_recorder(
        mut self,
        recorder: Arc<dyn crate::control_audit::ControlAuditRecorder>,
    ) -> Self {
        self.audit = Some(recorder);
        self
    }
}

impl ControlGrpc {
    /// The recorder an audited action needs, or `FAILED_PRECONDITION`: an
    /// action that could not be recorded is not taken (ADR-057 §3).
    fn require_audit(
        &self,
        what: &str,
    ) -> Result<&Arc<dyn crate::control_audit::ControlAuditRecorder>, Status> {
        self.audit.as_ref().ok_or_else(|| {
            Status::failed_precondition(format!(
                "{what} refused: no audit log is wired to record it (I-A7)"
            ))
        })
    }
}

/// Who asked: the certificate identity the TLS interceptor read, or a
/// fixed marker on the plaintext development profile.
fn control_actor<T>(req: &Request<T>) -> String {
    req.extensions()
        .get::<super::authz::AuthenticatedIdentity>()
        .map_or_else(|| "unauthenticated (no TLS)".to_owned(), |a| a.0.clone())
}

fn to_status(e: &ControlError) -> Status {
    match e {
        ControlError::AlreadyExists(msg) => Status::already_exists(msg.clone()),
        ControlError::NotFound(msg) => Status::not_found(msg.clone()),
        ControlError::QuotaExceeded(msg) | ControlError::Rejected(msg) => {
            Status::failed_precondition(msg.clone())
        }
        ControlError::NotPermitted(msg) => Status::permission_denied(msg.clone()),
    }
}

fn proto_tags(tags: &[i32]) -> Vec<ComplianceTag> {
    tags.iter()
        .filter_map(|&t| match t {
            1 => Some(ComplianceTag::Hipaa),
            2 => Some(ComplianceTag::Gdpr),
            3 => Some(ComplianceTag::RevFadp),
            4 => Some(ComplianceTag::SwissResidency),
            _ => None,
        })
        .collect()
}

fn proto_quota(q: Option<&pb::Quota>) -> Quota {
    q.map_or(
        Quota {
            capacity_bytes: 0,
            iops: 0,
            metadata_ops_per_sec: 0,
        },
        |q| Quota {
            capacity_bytes: q.capacity_bytes,
            iops: q.iops,
            metadata_ops_per_sec: q.metadata_ops_per_sec,
        },
    )
}

#[tonic::async_trait]
impl ControlService for ControlGrpc {
    async fn create_organization(
        &self,
        request: Request<pb::CreateOrganizationRequest>,
    ) -> Result<Response<pb::CreateOrganizationResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CreateOrganization");
        super::authz::require_admin(&request)?;
        let req = request.into_inner();
        let id = uuid::Uuid::new_v4().to_string();
        let org = Organization {
            id: id.clone(),
            name: req.name,
            compliance_tags: proto_tags(&req.compliance_tags),
            dedup_policy: DedupPolicy::CrossTenant,
            quota: proto_quota(req.quota.as_ref()),
            compression_enabled: false,
        };
        self.tenants.create_org(org).map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::CreateOrganizationResponse {
            org_id: Some(pb::OrgId { value: id }),
        }))
    }

    async fn create_project(
        &self,
        request: Request<pb::CreateProjectRequest>,
    ) -> Result<Response<pb::CreateProjectResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CreateProject");
        let org = request
            .get_ref()
            .org_id
            .as_ref()
            .map_or("", |o| o.value.as_str());
        super::authz::require_admin_or_tenant(&request, org)?;
        let req = request.into_inner();
        let org_id = req
            .org_id
            .as_ref()
            .map(|o| o.value.clone())
            .unwrap_or_default();
        let id = uuid::Uuid::new_v4().to_string();
        let proj = Project {
            id: id.clone(),
            org_id,
            name: req.name,
            compliance_tags: proto_tags(&req.compliance_tags),
            quota: proto_quota(req.quota.as_ref()),
        };
        self.tenants
            .create_project(proj)
            .map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::CreateProjectResponse {
            project_id: Some(pb::ProjectId { value: id }),
        }))
    }

    async fn create_workload(
        &self,
        request: Request<pb::CreateWorkloadRequest>,
    ) -> Result<Response<pb::CreateWorkloadResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CreateWorkload");
        let org = request
            .get_ref()
            .org_id
            .as_ref()
            .map_or("", |o| o.value.as_str());
        super::authz::require_admin_or_tenant(&request, org)?;
        let req = request.into_inner();
        let org_id = req
            .org_id
            .as_ref()
            .map(|o| o.value.clone())
            .unwrap_or_default();
        let project_id = req
            .project_id
            .as_ref()
            .map(|p| p.value.clone())
            .unwrap_or_default();
        let id = uuid::Uuid::new_v4().to_string();
        let wl = Workload {
            id: id.clone(),
            org_id,
            project_id,
            name: req.name,
            quota: proto_quota(req.quota.as_ref()),
        };
        self.tenants
            .create_workload(wl)
            .map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::CreateWorkloadResponse {
            workload_id: Some(pb::WorkloadId { value: id }),
        }))
    }

    async fn get_organization(
        &self,
        request: Request<pb::GetOrganizationRequest>,
    ) -> Result<Response<pb::Organization>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetOrganization");
        let org = request
            .get_ref()
            .org_id
            .as_ref()
            .map_or("", |o| o.value.as_str());
        super::authz::require_admin_or_tenant(&request, org)?;
        let req = request.into_inner();
        let org_id = req.org_id.as_ref().map_or("", |o| o.value.as_str());
        let org = self.tenants.get_org(org_id).map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::Organization {
            org_id: Some(pb::OrgId { value: org.id }),
            name: org.name,
            compliance_tags: vec![],
            quota: None,
            usage: None,
            created_at: None,
            dedup_policy: 0,
        }))
    }

    async fn list_organizations(
        &self,
        _request: Request<pb::ListOrganizationsRequest>,
    ) -> Result<Response<pb::ListOrganizationsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListOrganizations");
        super::authz::require_admin(&_request)?;
        let orgs = self.tenants.list_orgs();
        let proto_orgs: Vec<pb::Organization> = orgs
            .into_iter()
            .map(|o| pb::Organization {
                org_id: Some(pb::OrgId { value: o.id }),
                name: o.name,
                compliance_tags: vec![],
                dedup_policy: 0,
                quota: None,
                usage: None,
                created_at: None,
            })
            .collect();
        Ok(Response::new(pb::ListOrganizationsResponse {
            organizations: proto_orgs,
        }))
    }

    async fn create_namespace(
        &self,
        request: Request<pb::CreateNamespaceRequest>,
    ) -> Result<Response<pb::CreateNamespaceResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CreateNamespace");
        let org = request
            .get_ref()
            .org_id
            .as_ref()
            .map_or("", |o| o.value.as_str());
        super::authz::require_admin_or_tenant(&request, org)?;
        let req = request.into_inner();
        let org_id = req
            .org_id
            .as_ref()
            .map(|o| o.value.clone())
            .unwrap_or_default();
        let id = uuid::Uuid::new_v4().to_string();
        let ns = Namespace {
            id: id.clone(),
            org_id,
            project_id: String::new(),
            shard_id: String::new(),
            compliance_tags: vec![],
            read_only: false,
        };
        self.namespaces.create(ns).map_err(|e| to_status(&e))?;
        // Retrieve to get auto-assigned shard_id.
        let created = self.namespaces.get(&id).map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::CreateNamespaceResponse {
            namespace_id: Some(pb::NamespaceId { value: id }),
            shard_id: Some(pb::ShardId {
                value: created.shard_id,
            }),
        }))
    }

    async fn request_access(
        &self,
        request: Request<pb::AccessRequest>,
    ) -> Result<Response<pb::AccessRequestResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.RequestAccess");
        super::authz::require_admin(&request)?;
        // The requester is the admin the certificate names, not what the
        // client wrote. Without TLS (the development profile) there is no
        // certificate, and the client's field is all there is.
        let authenticated = request
            .extensions()
            .get::<super::authz::AuthenticatedIdentity>()
            .map(|i| i.0.clone());
        let req = request.into_inner();
        let requester = authenticated.unwrap_or_else(|| req.requester.clone());
        let id = uuid::Uuid::new_v4().to_string();
        let tenant_id = req
            .tenant_id
            .as_ref()
            .map(|o| o.value.clone())
            .unwrap_or_default();
        let (scope, scope_target) = match req.scope {
            Some(pb::access_request::Scope::Namespace(ns)) => {
                (iam::AccessScope::Namespace, ns.value)
            }
            Some(pb::access_request::Scope::Org(org)) => (iam::AccessScope::Tenant, org.value),
            None => (iam::AccessScope::Tenant, String::new()),
        };
        let access_req = iam::AccessRequest::new(
            &id,
            &requester,
            &tenant_id,
            scope,
            &scope_target,
            iam::AccessLevel::ReadWrite,
            24,
        );
        self.access_requests
            .lock()
            .lock_or_die("control_service.access_requests")
            .insert(id.clone(), access_req);
        Ok(Response::new(pb::AccessRequestResponse { request_id: id }))
    }

    async fn approve_access(
        &self,
        request: Request<pb::ApproveAccessRequest>,
    ) -> Result<Response<pb::ApproveAccessResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ApproveAccess");
        let role = super::authz::extract_role(&request);
        let req = request.into_inner();
        let mut requests = self
            .access_requests
            .lock()
            .lock_or_die("control_service.access_requests");
        let ar = requests
            .get_mut(&req.request_id)
            .ok_or_else(|| Status::not_found("access request not found"))?;
        // I-T4: only the target tenant answers; never the cluster admin.
        super::authz::check_tenant(role, &ar.tenant_id)?;
        ar.approve().map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::ApproveAccessResponse {}))
    }

    async fn deny_access(
        &self,
        request: Request<pb::DenyAccessRequest>,
    ) -> Result<Response<pb::DenyAccessResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.DenyAccess");
        let role = super::authz::extract_role(&request);
        let req = request.into_inner();
        let mut requests = self
            .access_requests
            .lock()
            .lock_or_die("control_service.access_requests");
        let ar = requests
            .get_mut(&req.request_id)
            .ok_or_else(|| Status::not_found("access request not found"))?;
        // I-T4: only the target tenant answers; never the cluster admin.
        super::authz::check_tenant(role, &ar.tenant_id)?;
        ar.deny().map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::DenyAccessResponse {}))
    }

    /// UNIMPLEMENTED until quotas are stored and enforced (owner decision
    /// 2026-12-21; D26a-iii precedent). It used to validate the scope and
    /// answer OK while storing nothing, so an admin could believe a quota
    /// was in force.
    async fn set_quota(
        &self,
        request: Request<pb::SetQuotaRequest>,
    ) -> Result<Response<pb::SetQuotaResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetQuota");
        super::authz::require_admin(&request)?;
        Err(Status::unimplemented(
            "SetQuota: quotas are not stored or enforced yet; nothing was changed",
        ))
    }

    /// UNIMPLEMENTED until compliance tags are stored (owner decision
    /// 2026-12-21), for the same reason as `set_quota`.
    async fn set_compliance_tags(
        &self,
        request: Request<pb::SetComplianceTagsRequest>,
    ) -> Result<Response<pb::SetComplianceTagsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetComplianceTags");
        super::authz::require_admin(&request)?;
        Err(Status::unimplemented(
            "SetComplianceTags: compliance tags set after creation are not stored yet; \
             nothing was changed",
        ))
    }

    async fn set_retention_hold(
        &self,
        request: Request<pb::SetRetentionHoldRequest>,
    ) -> Result<Response<pb::SetRetentionHoldResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetRetentionHold");
        super::authz::require_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        if req.hold_id.is_empty() {
            return Err(Status::invalid_argument("hold_id required"));
        }
        let scope = match req.scope {
            None => return Err(Status::invalid_argument("scope required")),
            Some(pb::set_retention_hold_request::Scope::OrgId(o)) => {
                let id = uuid::Uuid::parse_str(&o.value)
                    .map_err(|e| Status::invalid_argument(format!("org_id: {e}")))?;
                crate::retention::DurableHoldScope::Org(kiseki_common::ids::OrgId(id))
            }
            Some(pb::set_retention_hold_request::Scope::NamespaceId(n)) => {
                if n.value.is_empty() {
                    return Err(Status::invalid_argument("namespace_id required"));
                }
                crate::retention::DurableHoldScope::Namespace(n.value)
            }
        };
        // D28e: a hold is accepted only where the cluster can honour it:
        // recorded in the control-plane Raft, which every node's reclaim
        // fence reads (ADR-051 rev 2 Alternative C). Without that, the
        // hold would live in this process's memory only, so it is refused.
        let Some(registry) = self.hold_registry.as_ref() else {
            return Err(Status::failed_precondition(format!(
                "retention hold {:?} refused: this node has no control-plane Raft \
                 to record it durably, so the cluster cannot honour it (D28e)",
                req.hold_id
            )));
        };
        let recorder = self.require_audit("retention hold")?;
        let hold = crate::retention::DurableHold {
            hold_id: req.hold_id,
            scope,
            ttl_seconds: req.ttl_seconds,
            reason: req.reason,
        };
        // I-A7, route (a): recorded before the hold is set.
        crate::control_audit::audited(
            recorder.as_ref(),
            &actor,
            crate::control_audit::ControlAuditAction::SetRetentionHold(hold.clone()),
            registry.set_hold(hold),
        )
        .await?;
        Ok(Response::new(pb::SetRetentionHoldResponse {}))
    }

    async fn release_retention_hold(
        &self,
        request: Request<pb::ReleaseRetentionHoldRequest>,
    ) -> Result<Response<pb::ReleaseRetentionHoldResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ReleaseRetentionHold");
        super::authz::require_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        if let Some(registry) = self.hold_registry.as_ref() {
            let recorder = self.require_audit("retention hold release")?;
            // I-A7, route (a): recorded before the hold is released.
            crate::control_audit::audited(
                recorder.as_ref(),
                &actor,
                crate::control_audit::ControlAuditAction::ReleaseRetentionHold {
                    hold_id: req.hold_id.clone(),
                    scope: registry.hold_scope(&req.hold_id).await,
                },
                registry.release_hold(&req.hold_id),
            )
            .await?;
        } else {
            self.retention
                .release_hold(&req.hold_id)
                .map_err(|e| to_status(&e))?;
        }
        Ok(Response::new(pb::ReleaseRetentionHoldResponse {}))
    }

    async fn list_flavors(
        &self,
        _request: Request<pb::ListFlavorsRequest>,
    ) -> Result<Response<pb::ListFlavorsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListFlavors");
        // `api-contracts.md`: ListFlavors / MatchFlavor, Tenant Admin.
        super::authz::require_admin_or_any_tenant(&_request)?;
        let flavors = flavor::default_flavors();
        let proto_flavors: Vec<pb::Flavor> = flavors
            .iter()
            .map(|f| pb::Flavor {
                flavor_id: f.name.clone(),
                name: f.name.clone(),
                protocols: vec![f.protocol.clone()],
                transports: vec![f.transport.clone()],
                topology: f.topology.clone(),
            })
            .collect();
        Ok(Response::new(pb::ListFlavorsResponse {
            flavors: proto_flavors,
        }))
    }

    async fn match_flavor(
        &self,
        request: Request<pb::MatchFlavorRequest>,
    ) -> Result<Response<pb::MatchFlavorResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.MatchFlavor");
        super::authz::require_admin_or_any_tenant(&request)?;
        let req = request.into_inner();
        let available = flavor::default_flavors();
        let requested_proto = req.requested.unwrap_or_default();
        let requested = flavor::Flavor {
            name: requested_proto.name,
            protocol: requested_proto
                .protocols
                .first()
                .cloned()
                .unwrap_or_default(),
            transport: requested_proto
                .transports
                .first()
                .cloned()
                .unwrap_or_default(),
            topology: requested_proto.topology,
        };
        let matched = flavor::match_best_fit(&available, &requested);
        let provided = matched.map(|f| pb::Flavor {
            flavor_id: f.name.clone(),
            name: f.name,
            protocols: vec![f.protocol],
            transports: vec![f.transport],
            topology: f.topology,
        });
        Ok(Response::new(pb::MatchFlavorResponse {
            provided,
            mismatches: vec![],
        }))
    }

    async fn register_peer(
        &self,
        request: Request<pb::RegisterPeerRequest>,
    ) -> Result<Response<pb::RegisterPeerResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.RegisterPeer");
        super::authz::require_admin(&request)?;
        let req = request.into_inner();
        let peer_id = uuid::Uuid::new_v4().to_string();
        let peer = Peer {
            site_id: req.site_name.clone(),
            endpoint: req.endpoint,
            connected: false,
            replication_mode: "async".to_owned(),
            config_sync: false,
            data_cipher_only: false,
        };
        self.federation.register(peer).map_err(|e| to_status(&e))?;
        Ok(Response::new(pb::RegisterPeerResponse { peer_id }))
    }

    async fn list_peers(
        &self,
        _request: Request<pb::ListPeersRequest>,
    ) -> Result<Response<pb::ListPeersResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListPeers");
        super::authz::require_admin(&_request)?;
        let peers = self.federation.list_peers();
        let proto_peers = peers
            .into_iter()
            .map(|p| pb::FederationPeer {
                peer_id: p.peer_id.clone(),
                site_name: p.peer_id,
                endpoint: p.endpoint,
                status: match p.status {
                    crate::federation::PeerStatus::Active
                    | crate::federation::PeerStatus::Syncing => "connected".to_owned(),
                    _ => "disconnected".to_owned(),
                },
            })
            .collect();
        Ok(Response::new(pb::ListPeersResponse { peers: proto_peers }))
    }

    async fn set_maintenance_mode(
        &self,
        request: Request<pb::SetMaintenanceModeRequest>,
    ) -> Result<Response<pb::SetMaintenanceModeResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetMaintenanceMode");
        super::authz::require_admin(&request)?;
        let req = request.into_inner();
        if req.enabled {
            self.maintenance.enable();
            self.namespaces.set_read_only(true);
        } else {
            self.maintenance.disable();
            self.namespaces.set_read_only(false);
        }
        Ok(Response::new(pb::SetMaintenanceModeResponse {}))
    }
}

#[cfg(test)]
mod retention_hold_tests {
    use super::*;

    fn admin<T>(mut req: Request<T>) -> Request<T> {
        req.extensions_mut()
            .insert(super::super::authz::AuthenticatedRole(
                super::super::authz::CallerRole::ClusterAdmin,
            ));
        req
    }

    #[derive(Default)]
    struct Recorder {
        set: std::sync::Mutex<Vec<crate::retention::DurableHold>>,
        released: std::sync::Mutex<Vec<String>>,
    }

    #[tonic::async_trait]
    impl crate::retention::RetentionHoldRegistry for Recorder {
        async fn set_hold(&self, hold: crate::retention::DurableHold) -> Result<(), Status> {
            self.set.lock().unwrap().push(hold);
            Ok(())
        }
        async fn release_hold(&self, hold_id: &str) -> Result<(), Status> {
            self.released.lock().unwrap().push(hold_id.to_owned());
            Ok(())
        }
    }

    struct NoAudit;

    #[tonic::async_trait]
    impl crate::control_audit::ControlAuditRecorder for NoAudit {
        async fn commit(
            &self,
            _: &str,
            _: &crate::control_audit::ControlAuditAction,
            _: &crate::control_audit::AuditPhase,
        ) -> Result<(), Status> {
            Ok(())
        }
    }

    /// D28e: with a durable registry the hold is recorded there, with its
    /// scope, and a release goes there too.
    #[tokio::test]
    async fn a_retention_hold_is_recorded_in_the_durable_registry() {
        let rec = Arc::new(Recorder::default());
        let svc =
            ControlGrpc::new(Arc::new(TenantStore::new()))
                .with_hold_registry(
                    Arc::clone(&rec) as Arc<dyn crate::retention::RetentionHoldRegistry>
                )
                .with_audit_recorder(Arc::new(NoAudit));
        svc.set_retention_hold(admin(Request::new(pb::SetRetentionHoldRequest {
            hold_id: "litigation-1".to_owned(),
            scope: Some(pb::set_retention_hold_request::Scope::NamespaceId(
                pb::NamespaceId {
                    value: "trials".to_owned(),
                },
            )),
            ttl_seconds: 30,
            reason: "case 7".to_owned(),
        })))
        .await
        .expect("accepted");
        assert_eq!(
            *rec.set.lock().unwrap(),
            vec![crate::retention::DurableHold {
                hold_id: "litigation-1".to_owned(),
                scope: crate::retention::DurableHoldScope::Namespace("trials".to_owned()),
                ttl_seconds: 30,
                reason: "case 7".to_owned(),
            }]
        );
        svc.release_retention_hold(admin(Request::new(pb::ReleaseRetentionHoldRequest {
            hold_id: "litigation-1".to_owned(),
        })))
        .await
        .expect("released");
        assert_eq!(
            *rec.released.lock().unwrap(),
            vec!["litigation-1".to_owned()]
        );
    }

    /// D28e: a hold the cluster cannot honour is refused, not accepted.
    #[tokio::test]
    async fn a_retention_hold_is_refused_without_a_durable_registry() {
        let svc = ControlGrpc::new(Arc::new(TenantStore::new()));
        let mut req = Request::new(pb::SetRetentionHoldRequest {
            hold_id: "litigation-1".to_owned(),
            scope: Some(pb::set_retention_hold_request::Scope::NamespaceId(
                pb::NamespaceId {
                    value: "trials".to_owned(),
                },
            )),
            ttl_seconds: 0,
            reason: String::new(),
        });
        req.extensions_mut()
            .insert(super::super::authz::AuthenticatedRole(
                super::super::authz::CallerRole::ClusterAdmin,
            ));
        let err = svc.set_retention_hold(req).await.expect_err("must refuse");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err}");
        assert!(err.message().contains("D28e"), "{err}");
    }
}

/// I-A7 policy changes, route (a): a retention hold is recorded before it
/// is set or released, and its outcome after.
#[cfg(test)]
mod hold_audit_tests {
    use super::*;
    use crate::control_audit::{AuditPhase, ControlAuditAction, ControlAuditRecorder};
    use crate::retention::{DurableHold, DurableHoldScope, RetentionHoldRegistry};

    /// One ordered log shared by the recorder and the registry.
    #[derive(Default)]
    struct Trail {
        log: std::sync::Mutex<Vec<String>>,
        refuse_audit: bool,
        refuse_effect: bool,
        /// Commit `Requested`, refuse every outcome record.
        refuse_outcome: bool,
    }

    #[tonic::async_trait]
    impl ControlAuditRecorder for Trail {
        async fn commit(
            &self,
            actor: &str,
            action: &ControlAuditAction,
            phase: &AuditPhase,
        ) -> Result<(), Status> {
            if self.refuse_audit || (self.refuse_outcome && *phase != AuditPhase::Requested) {
                return Err(Status::unavailable("no quorum"));
            }
            let what = match action {
                ControlAuditAction::SetRetentionHold(h) => format!("set {}", h.hold_id),
                ControlAuditAction::ReleaseRetentionHold { hold_id, scope } => {
                    format!("release {hold_id} {scope:?}")
                }
                ControlAuditAction::CreateNamespace { namespace_id, .. } => {
                    format!("create namespace {namespace_id}")
                }
            };
            self.log
                .lock()
                .unwrap()
                .push(format!("audit {actor} {what} {phase:?}"));
            Ok(())
        }
    }

    #[tonic::async_trait]
    impl RetentionHoldRegistry for Trail {
        async fn set_hold(&self, hold: DurableHold) -> Result<(), Status> {
            if self.refuse_effect {
                return Err(Status::unavailable("not the leader"));
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("effect set {}", hold.hold_id));
            Ok(())
        }
        async fn release_hold(&self, hold_id: &str) -> Result<(), Status> {
            if self.refuse_effect {
                return Err(Status::unavailable("not the leader"));
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("effect release {hold_id}"));
            Ok(())
        }
        async fn hold_scope(&self, hold_id: &str) -> Option<DurableHoldScope> {
            (hold_id == "lit-1").then(|| DurableHoldScope::Namespace("trials".into()))
        }
    }

    fn svc(trail: &Arc<Trail>) -> ControlGrpc {
        ControlGrpc::new(Arc::new(TenantStore::new()))
            .with_hold_registry(Arc::clone(trail) as Arc<dyn RetentionHoldRegistry>)
            .with_audit_recorder(Arc::clone(trail) as Arc<dyn ControlAuditRecorder>)
    }

    fn as_alice<T>(mut req: Request<T>) -> Request<T> {
        req.extensions_mut()
            .insert(super::super::authz::AuthenticatedRole(
                super::super::authz::CallerRole::ClusterAdmin,
            ));
        req.extensions_mut()
            .insert(super::super::authz::AuthenticatedIdentity(
                "CN=ops-alice".into(),
            ));
        req
    }

    fn set_req() -> Request<pb::SetRetentionHoldRequest> {
        as_alice(Request::new(pb::SetRetentionHoldRequest {
            hold_id: "lit-1".to_owned(),
            scope: Some(pb::set_retention_hold_request::Scope::NamespaceId(
                pb::NamespaceId {
                    value: "trials".to_owned(),
                },
            )),
            ttl_seconds: 0,
            reason: "case 7".to_owned(),
        }))
    }

    fn release_req() -> Request<pb::ReleaseRetentionHoldRequest> {
        as_alice(Request::new(pb::ReleaseRetentionHoldRequest {
            hold_id: "lit-1".to_owned(),
        }))
    }

    /// Owner decision 2026-12-21: a policy RPC that stores nothing answers
    /// UNIMPLEMENTED, not OK, so no admin believes a quota or a compliance
    /// tag is in force (the D26a-iii 501 precedent). Authorization still
    /// comes first.
    #[tokio::test]
    async fn quota_and_compliance_tags_are_unimplemented_not_silently_ok() {
        let s = svc(&Arc::new(Trail::default()));
        let org = || pb::OrgId {
            value: "org-1".to_owned(),
        };
        let err = s
            .set_quota(as_alice(Request::new(pb::SetQuotaRequest {
                scope: Some(pb::set_quota_request::Scope::OrgId(org())),
                quota: None,
            })))
            .await
            .expect_err("SetQuota stores nothing");
        assert_eq!(err.code(), tonic::Code::Unimplemented, "{err:?}");
        let err = s
            .set_compliance_tags(as_alice(Request::new(pb::SetComplianceTagsRequest {
                scope: Some(pb::set_compliance_tags_request::Scope::OrgId(org())),
                tags: Vec::new(),
            })))
            .await
            .expect_err("SetComplianceTags stores nothing");
        assert_eq!(err.code(), tonic::Code::Unimplemented, "{err:?}");
        // An unauthenticated caller is still refused as before.
        let err = s
            .set_quota(Request::new(pb::SetQuotaRequest {
                scope: Some(pb::set_quota_request::Scope::OrgId(org())),
                quota: None,
            }))
            .await
            .expect_err("no role");
        assert_ne!(err.code(), tonic::Code::Unimplemented, "{err:?}");
    }

    #[tokio::test]
    async fn a_retention_hold_is_recorded_before_and_after() {
        let trail = Arc::new(Trail::default());
        let s = svc(&trail);
        s.set_retention_hold(set_req()).await.expect("set");
        s.release_retention_hold(release_req())
            .await
            .expect("release");
        assert_eq!(
            *trail.log.lock().unwrap(),
            vec![
                "audit CN=ops-alice set lit-1 Requested",
                "effect set lit-1",
                "audit CN=ops-alice set lit-1 Applied",
                "audit CN=ops-alice release lit-1 Some(Namespace(\"trials\")) Requested",
                "effect release lit-1",
                "audit CN=ops-alice release lit-1 Some(Namespace(\"trials\")) Applied",
            ]
        );
    }

    #[tokio::test]
    async fn a_retention_hold_the_audit_log_cannot_record_is_not_set_or_released() {
        let trail = Arc::new(Trail {
            refuse_audit: true,
            ..Trail::default()
        });
        let s = svc(&trail);
        let err = s.set_retention_hold(set_req()).await.expect_err("set");
        assert_eq!(err.code(), tonic::Code::Unavailable, "{err}");
        let err = s
            .release_retention_hold(release_req())
            .await
            .expect_err("release");
        assert_eq!(err.code(), tonic::Code::Unavailable, "{err}");
        assert!(
            trail.log.lock().unwrap().is_empty(),
            "an unrecorded effect ran"
        );
    }

    #[tokio::test]
    async fn a_refused_retention_hold_is_recorded_as_refused() {
        let trail = Arc::new(Trail {
            refuse_effect: true,
            ..Trail::default()
        });
        let s = svc(&trail);
        s.set_retention_hold(set_req()).await.expect_err("set");
        assert_eq!(
            *trail.log.lock().unwrap(),
            vec![
                "audit CN=ops-alice set lit-1 Requested",
                "audit CN=ops-alice set lit-1 Refused(\"not the leader\")",
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_release_is_recorded_as_refused() {
        let trail = Arc::new(Trail {
            refuse_effect: true,
            ..Trail::default()
        });
        let s = svc(&trail);
        s.release_retention_hold(release_req())
            .await
            .expect_err("release");
        assert_eq!(
            *trail.log.lock().unwrap(),
            vec![
                "audit CN=ops-alice release lit-1 Some(Namespace(\"trials\")) Requested",
                "audit CN=ops-alice release lit-1 Some(Namespace(\"trials\")) Refused(\"not the leader\")",
            ]
        );
    }

    /// An outcome record that cannot commit is logged, not returned: the
    /// effect has happened, so the caller is told it succeeded.
    #[tokio::test]
    async fn an_unrecorded_outcome_does_not_fail_an_applied_hold() {
        let trail = Arc::new(Trail {
            refuse_outcome: true,
            ..Trail::default()
        });
        let s = svc(&trail);
        s.set_retention_hold(set_req())
            .await
            .expect("the hold was set");
        assert_eq!(
            *trail.log.lock().unwrap(),
            vec!["audit CN=ops-alice set lit-1 Requested", "effect set lit-1"]
        );
    }

    /// ADR-057 §3: a hold that could not be recorded is not set, so a
    /// registry without a recorder refuses.
    #[tokio::test]
    async fn a_retention_hold_without_an_audit_recorder_is_refused() {
        let trail = Arc::new(Trail::default());
        let s = ControlGrpc::new(Arc::new(TenantStore::new()))
            .with_hold_registry(Arc::clone(&trail) as Arc<dyn RetentionHoldRegistry>);
        let err = s.set_retention_hold(set_req()).await.expect_err("set");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err}");
        let err = s
            .release_retention_hold(release_req())
            .await
            .expect_err("release");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err}");
        assert!(trail.log.lock().unwrap().is_empty());
        let _ = DurableHoldScope::Namespace(String::new());
    }
}

/// D26a-ii: every `ControlService` method checks who calls it.
#[cfg(test)]
mod role_tests {
    use super::super::authz::{AuthenticatedRole, CallerRole};
    use super::*;
    use kiseki_common::ids::OrgId;
    use tonic::Code;

    fn as_role<T>(role: CallerRole, body: T) -> Request<T> {
        let mut req = Request::new(body);
        req.extensions_mut().insert(AuthenticatedRole(role));
        req
    }

    fn denied<T: std::fmt::Debug>(r: Result<T, Status>) -> bool {
        matches!(r, Err(ref s) if s.code() == Code::PermissionDenied)
    }

    /// Only the cluster admin creates a tenant or asks for access to one.
    /// Each tenant provisions inside its own org only. Only the target
    /// tenant answers an access request, never the cluster admin (I-T4).
    /// An SRE does none of these.
    #[tokio::test]
    async fn each_control_method_admits_only_its_callers() {
        let svc = ControlGrpc::new(Arc::new(TenantStore::new()));
        let admin = CallerRole::ClusterAdmin;
        let org_req = || pb::CreateOrganizationRequest {
            name: "acme".to_owned(),
            ..Default::default()
        };

        // Creating a tenant: the cluster admin only.
        let stranger = CallerRole::Tenant(OrgId(uuid::Uuid::from_u128(9)));
        assert!(denied(
            svc.create_organization(as_role(stranger, org_req())).await
        ));
        assert!(denied(
            svc.create_organization(as_role(CallerRole::Sre, org_req()))
                .await
        ));
        let org = svc
            .create_organization(as_role(admin, org_req()))
            .await
            .expect("admin creates an org")
            .into_inner()
            .org_id
            .unwrap()
            .value;
        let tenant = CallerRole::Tenant(OrgId(uuid::Uuid::parse_str(&org).unwrap()));
        assert!(denied(
            svc.list_organizations(as_role(tenant, pb::ListOrganizationsRequest::default()))
                .await
        ));

        // Provisioning inside the org: that tenant or the admin, nobody else.
        let proj = || pb::CreateProjectRequest {
            org_id: Some(pb::OrgId { value: org.clone() }),
            name: "p".to_owned(),
            ..Default::default()
        };
        assert!(svc.create_project(as_role(tenant, proj())).await.is_ok());
        assert!(svc.create_project(as_role(admin, proj())).await.is_ok());
        assert!(denied(svc.create_project(as_role(stranger, proj())).await));
        assert!(denied(
            svc.create_project(as_role(CallerRole::Sre, proj())).await
        ));
        let get = || pb::GetOrganizationRequest {
            org_id: Some(pb::OrgId { value: org.clone() }),
        };
        assert!(svc.get_organization(as_role(tenant, get())).await.is_ok());
        assert!(denied(svc.get_organization(as_role(stranger, get())).await));

        // Access: the admin asks, only the tenant answers.
        let ask = || pb::AccessRequest {
            requester: "ops".to_owned(),
            tenant_id: Some(pb::OrgId { value: org.clone() }),
            ..Default::default()
        };
        assert!(denied(svc.request_access(as_role(tenant, ask())).await));
        let id = svc
            .request_access(as_role(admin, ask()))
            .await
            .expect("admin asks")
            .into_inner()
            .request_id;
        let approve = || pb::ApproveAccessRequest {
            request_id: id.clone(),
            ..Default::default()
        };
        assert!(
            denied(svc.approve_access(as_role(admin, approve())).await),
            "the cluster admin approved its own access"
        );
        assert!(denied(
            svc.approve_access(as_role(stranger, approve())).await
        ));
        assert!(denied(
            svc.deny_access(as_role(
                stranger,
                pb::DenyAccessRequest {
                    request_id: id.clone(),
                    ..Default::default()
                }
            ))
            .await
        ));
        svc.approve_access(as_role(tenant, approve()))
            .await
            .expect("the tenant approves");
    }

    /// `api-contracts.md`: the flavor catalog is a Tenant Admin read. The
    /// cluster admin may read it too. An SRE or unauthenticated caller may
    /// not.
    #[tokio::test]
    async fn the_flavor_catalog_is_readable_by_tenants() {
        let svc = ControlGrpc::new(Arc::new(TenantStore::new()));
        let tenant = CallerRole::Tenant(OrgId(uuid::Uuid::from_u128(3)));
        for (role, ok) in [
            (tenant, true),
            (CallerRole::ClusterAdmin, true),
            (CallerRole::Sre, false),
            (CallerRole::Unknown, false),
        ] {
            let r = svc
                .list_flavors(as_role(role, pb::ListFlavorsRequest::default()))
                .await;
            assert_eq!(r.is_ok(), ok, "list_flavors as {role:?}");
            let r = svc
                .match_flavor(as_role(role, pb::MatchFlavorRequest::default()))
                .await;
            assert_eq!(!denied(r), ok, "match_flavor as {role:?}");
        }
    }

    /// The access request's requester is the admin the certificate names;
    /// a different name in the request body is ignored.
    #[tokio::test]
    async fn the_requester_is_the_certificate_identity() {
        let svc = ControlGrpc::new(Arc::new(TenantStore::new()));
        let mut req = as_role(
            CallerRole::ClusterAdmin,
            pb::AccessRequest {
                requester: "someone-else".to_owned(),
                tenant_id: Some(pb::OrgId {
                    value: uuid::Uuid::from_u128(4).to_string(),
                }),
                ..Default::default()
            },
        );
        req.extensions_mut()
            .insert(super::super::authz::AuthenticatedIdentity(
                "CN=alice".to_owned(),
            ));
        let id = svc
            .request_access(req)
            .await
            .expect("admin asks")
            .into_inner()
            .request_id;
        let recorded = svc
            .access_requests
            .lock()
            .unwrap()
            .get(&id)
            .map(|r| r.requester_id.clone());
        assert_eq!(recorded.as_deref(), Some("CN=alice"));
    }
}
