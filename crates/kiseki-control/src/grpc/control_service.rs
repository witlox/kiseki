//! gRPC `ControlService` implementation.
//!
//! Wraps in-memory control-plane stores. Maps domain errors to `tonic::Status`.

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId};
use kiseki_common::tenancy::{ComplianceTag, DedupPolicy, Quota};
use kiseki_proto::v1::control_service_server::ControlService;
use kiseki_proto::v1::{self as pb};
use tonic::{Request, Response, Status};

use crate::control_audit::{audited, ControlAuditAction};
use crate::error::ControlError;
use crate::federation::{FederationRegistry, Peer};
use crate::flavor;
use crate::iam;
use crate::maintenance::ClusterMaintenance;
use crate::namespace::{Namespace, NamespaceStore};
use crate::retention::RetentionStore;
use crate::tenant::{Organization, Project, TenantStore, Workload};

/// gRPC handler wrapping the control-plane stores.
pub struct ControlGrpc {
    tenants: Arc<TenantStore>,
    namespaces: Arc<NamespaceStore>,
    retention: RetentionStore,
    federation: Arc<FederationRegistry>,
    maintenance: Option<Arc<dyn ClusterMaintenance>>,
    /// I-T4: cluster-wide where the node has a control plane.
    access_requests: Arc<dyn iam::AccessRequestRegistry>,
    /// D28e: where holds are recorded durably. `None` refuses holds.
    hold_registry: Option<Arc<dyn crate::retention::RetentionHoldRegistry>>,
    /// I-K9: where an organisation's tags bind every node. `None` refuses them.
    tenant_tags: Option<Arc<dyn crate::tenant::TenantTagRegistry>>,
    /// ADR-058: where S3 access keys are recorded. `None` refuses them.
    access_keys: Option<Arc<dyn crate::access_keys::AccessKeyRegistry>>,
    /// ADR-059 D1: the objects that no name leads to. `None` refuses.
    unnamed: Option<Arc<dyn crate::unnamed::UnnamedObjects>>,
    /// ADR-059 D8: where rights are recorded. `None` refuses them.
    pub(super) rights: Option<Arc<dyn crate::rights::RightsRegistry>>,
    /// `I-NG7`: which records tenants want. `None` refuses to set any.
    pub(super) pin_limits: Option<Arc<dyn crate::read_pins::PinLimits>>,
    /// `I-L13`: which shards are kept. `None` refuses to set it.
    pub(super) kept_shards: Option<Arc<dyn crate::kept_shards::KeptShards>>,
    pub(super) first_shards: Option<Arc<dyn crate::first_shards::FirstShards>>,
    /// `I-K14`: whose data is compressed. `None` refuses to turn it on.
    pub(super) compression: Option<Arc<dyn crate::compression::Compression>>,
    /// `I-NG6c`: in which buckets clients get keys. `None` refuses to set any.
    pub(super) crypto_boundaries: Option<Arc<dyn crate::crypto_boundary::CryptoBoundaries>>,
    /// `I-T2`: how much each tenant may take. `None` refuses to set a limit.
    pub(super) quotas: Option<Arc<dyn crate::quotas::Quotas>>,
    pub(super) advisory_policies: Option<Arc<dyn crate::advisory_policy::AdvisoryPolicies>>,
    /// `None`: this server has no control-plane group.
    pub(super) cache_policies: Option<Arc<dyn crate::cache_policy::CachePolicies>>,
    /// `None`: this server asks no key providers of tenants.
    pub(super) own_keys: Option<Arc<dyn crate::own_keys::OwnKeyAtNode>>,
    pub(super) operation_records: Option<Arc<dyn crate::operation_records::RecordsRegistry>>,
    /// `I-A2`: where a tenant's admin reads them.
    pub(super) records_reader: Option<Arc<dyn crate::operation_records::RecordsReader>>,
    /// `I-A8`: when records leave. `None` where there are none.
    pub(super) records_keeper: Option<Arc<dyn crate::operation_records::RecordsKeeper>>,
    pub(super) destroyed_keys: Option<Arc<dyn crate::operation_records::DestroyedKeys>>,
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
            federation: Arc::new(FederationRegistry::new()),
            maintenance: None,
            access_requests: Arc::new(iam::LocalAccessRequests::default()),
            hold_registry: None,
            tenant_tags: None,
            access_keys: None,
            unnamed: None,
            rights: None,
            pin_limits: None,
            kept_shards: None,
            first_shards: None,
            compression: None,
            crypto_boundaries: None,
            quotas: None,
            advisory_policies: None,
            cache_policies: None,
            own_keys: None,
            operation_records: None,
            records_reader: None,
            records_keeper: None,
            destroyed_keys: None,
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

    /// I-K9: record organisations' tags in `registry` (the control-plane Raft).
    #[must_use]
    pub fn with_tenant_tags(mut self, registry: Arc<dyn crate::tenant::TenantTagRegistry>) -> Self {
        self.tenant_tags = Some(registry);
        self
    }

    /// ADR-058: record S3 access keys in `registry` (the control-plane Raft).
    #[must_use]
    pub fn with_access_keys(
        mut self,
        registry: Arc<dyn crate::access_keys::AccessKeyRegistry>,
    ) -> Self {
        self.access_keys = Some(registry);
        self
    }

    /// ADR-059 D1: let a tenant's admin name or remove its objects that no
    /// name leads to, which `objects` has.
    #[must_use]
    pub fn with_unnamed_objects(
        mut self,
        objects: Arc<dyn crate::unnamed::UnnamedObjects>,
    ) -> Self {
        self.unnamed = Some(objects);
        self
    }

    /// ADR-059 D8: record the rights inside a tenant in `registry` (the
    /// control-plane Raft).
    #[must_use]
    pub fn with_rights(mut self, registry: Arc<dyn crate::rights::RightsRegistry>) -> Self {
        self.rights = Some(registry);
        self
    }

    /// `I-V4`: keep in `limits` (the control-plane Raft) how long read pins may last.
    #[must_use]
    pub fn with_pin_limits(mut self, limits: Arc<dyn crate::read_pins::PinLimits>) -> Self {
        self.pin_limits = Some(limits);
        self
    }

    /// `I-T2`: keep in `kept` (the control-plane Raft) how much each tenant may take.
    #[must_use]
    pub fn with_quotas(mut self, kept: Arc<dyn crate::quotas::Quotas>) -> Self {
        self.quotas = Some(kept);
        self
    }

    /// `I-O6`: keep in `kept` (the control-plane Raft) whether the cluster is in maintenance.
    #[must_use]
    pub fn with_maintenance(mut self, kept: Arc<dyn ClusterMaintenance>) -> Self {
        self.maintenance = Some(kept);
        self
    }

    /// `I-L13`: keep in `kept` (the control-plane Raft) which shards tenants want to keep.
    #[must_use]
    pub fn with_kept_shards(mut self, kept: Arc<dyn crate::kept_shards::KeptShards>) -> Self {
        self.kept_shards = Some(kept);
        self
    }

    /// `I-L10`: keep in `kept` (the control-plane Raft) the bounds of tenants, and make buckets
    /// there.
    #[must_use]
    pub fn with_first_shards(mut self, kept: Arc<dyn crate::first_shards::FirstShards>) -> Self {
        self.first_shards = Some(kept);
        self
    }

    /// `I-K14`: keep in `kept` (the control-plane Raft) whose data is compressed.
    #[must_use]
    pub fn with_compression(mut self, kept: Arc<dyn crate::compression::Compression>) -> Self {
        self.compression = Some(kept);
        self
    }

    /// `I-NG6c`: keep in `kept` (the control-plane Raft) in which buckets clients get keys.
    #[must_use]
    pub fn with_crypto_boundaries(
        mut self,
        kept: Arc<dyn crate::crypto_boundary::CryptoBoundaries>,
    ) -> Self {
        self.crypto_boundaries = Some(kept);
        self
    }

    /// `I-WA12`: keep in `policies` (the control-plane Raft) whether the advisory service is on, and
    /// for how much.
    #[must_use]
    pub fn with_advisory_policies(
        mut self,
        policies: Arc<dyn crate::advisory_policy::AdvisoryPolicies>,
    ) -> Self {
        self.advisory_policies = Some(policies);
        self
    }

    /// `I-CC9`: keep in `policies` (the control-plane Raft) what clients may keep on their disks.
    #[must_use]
    pub fn with_cache_policies(
        mut self,
        policies: Arc<dyn crate::cache_policy::CachePolicies>,
    ) -> Self {
        self.cache_policies = Some(policies);
        self
    }

    /// ADR-028: ask tenants' key providers through `node`.
    #[must_use]
    pub fn with_own_keys(mut self, node: Arc<dyn crate::own_keys::OwnKeyAtNode>) -> Self {
        self.own_keys = Some(node);
        self
    }

    /// `I-NG7`: keep in `registry` (the control-plane Raft) which records tenants want.
    #[must_use]
    pub fn with_operation_records(
        mut self,
        registry: Arc<dyn crate::operation_records::RecordsRegistry>,
    ) -> Self {
        self.operation_records = Some(registry);
        self
    }

    /// `I-A2`: a tenant's admin reads its records from `reader`.
    #[must_use]
    pub fn with_records_reader(
        mut self,
        reader: Arc<dyn crate::operation_records::RecordsReader>,
    ) -> Self {
        self.records_reader = Some(reader);
        self
    }

    /// `I-A8`: admins say to `keeper` when records may leave.
    #[must_use]
    pub fn with_records_keeper(
        mut self,
        keeper: Arc<dyn crate::operation_records::RecordsKeeper>,
    ) -> Self {
        self.records_keeper = Some(keeper);
        self
    }

    /// `I-T4`: `keys` says whose key is destroyed, so that a cluster admin may end that tenant's pipeline.
    #[must_use]
    pub fn with_destroyed_keys(
        mut self,
        keys: Arc<dyn crate::operation_records::DestroyedKeys>,
    ) -> Self {
        self.destroyed_keys = Some(keys);
        self
    }

    /// I-T4: keep access requests and their answers in `registry` (the
    /// control-plane Raft), so an approval holds on every node.
    #[must_use]
    pub fn with_access_requests(mut self, registry: Arc<dyn iam::AccessRequestRegistry>) -> Self {
        self.access_requests = registry;
        self
    }

    /// I-A7: record audited actions through `recorder` (the replicated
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
    pub(super) fn require_audit(
        &self,
        what: &str,
    ) -> Result<&Arc<dyn crate::control_audit::ControlAuditRecorder>, Status> {
        self.audit.as_ref().ok_or_else(|| {
            Status::failed_precondition(format!(
                "{what} refused: no audit log is wired to record it (I-A7)"
            ))
        })
    }

    /// Where access keys are recorded, if this node can record one now.
    async fn ready_access_keys(
        &self,
    ) -> Result<Arc<dyn crate::access_keys::AccessKeyRegistry>, Status> {
        let registry = self.access_keys.as_ref().ok_or_else(|| {
            Status::failed_precondition(
                "a server without a control-plane group has no S3 access keys",
            )
        })?;
        registry.ready().await?;
        Ok(Arc::clone(registry))
    }

    /// The objects that no name leads to.
    fn unnamed_objects(&self) -> Result<Arc<dyn crate::unnamed::UnnamedObjects>, Status> {
        self.unnamed.clone().ok_or_else(|| {
            Status::failed_precondition("this server stores no objects, so none without a name")
        })
    }

    /// Run a change to this node's own stores under audit (I-A7, route
    /// (a)): recorded first, refused if it cannot be.
    async fn recorded<T: Send + 'static>(
        &self,
        what: &str,
        actor: String,
        action: ControlAuditAction,
        change: impl FnOnce() -> Result<T, ControlError> + Send + 'static,
    ) -> Result<T, Status> {
        let recorder = Arc::clone(self.require_audit(what)?);
        audited(recorder, actor, action, move || async move {
            change().map_err(|e| to_status(&e))
        })
        .await
    }

    /// I-T4: the tenant's answer to an access request, in that tenant's
    /// trail. A request that is not the caller's to answer, or is already
    /// answered, is refused unrecorded: nothing is attempted.
    async fn answer_access(
        &self,
        role: super::authz::CallerRole,
        actor: String,
        request_id: String,
        approve: bool,
        reason: String,
    ) -> Result<(), Status> {
        let ar = self
            .access_requests
            .get(&request_id)
            .await
            .ok_or_else(|| Status::not_found("access request not found"))?;
        // I-T4: only the target tenant answers; never the cluster admin.
        super::authz::check_tenant(role, &ar.tenant_id)?;
        // The same answer again goes ahead and is recorded: the first reply may
        // have been lost, and its record left unconfirmed.
        if ar.status != iam::RequestStatus::Pending && !ar.answered(approve) {
            return Err(Status::failed_precondition(format!(
                "access request is already {:?}",
                ar.status
            )));
        }
        let recorder = Arc::clone(self.require_audit("access answer")?);
        let action = ControlAuditAction::AnswerAccess {
            request_id: request_id.clone(),
            tenant: org_id_of(&ar.tenant_id),
            requester: ar.requester_id,
            approve,
            reason,
        };
        let requests = Arc::clone(&self.access_requests);
        audited(recorder, actor, action, move || async move {
            requests.answer(&request_id, approve).await
        })
        .await
    }
}

/// The organization an id names, for attributing a record; `None` if it is
/// not one.
impl ControlGrpc {
    /// The tenant whose data a hold's scope is, in whose trail its record
    /// goes: as the shard map says, else as this node's own namespaces do.
    async fn hold_owner(
        &self,
        registry: &dyn crate::retention::RetentionHoldRegistry,
        scope: &crate::retention::DurableHoldScope,
    ) -> Option<kiseki_common::ids::OrgId> {
        if let Some(tenant) = registry.hold_tenant(scope).await {
            return Some(tenant);
        }
        match scope {
            crate::retention::DurableHoldScope::Namespace(ns) => {
                org_id_of(&self.namespaces.get(ns).ok()?.org_id)
            }
            crate::retention::DurableHoldScope::Org(org) => Some(*org),
        }
    }
}

pub(super) fn asked_namespace(id: Option<&pb::NamespaceId>) -> Result<NamespaceId, Status> {
    let id = id.and_then(|id| uuid::Uuid::parse_str(&id.value).ok());
    id.map(NamespaceId)
        .ok_or_else(|| Status::invalid_argument("namespace_id is not a UUID"))
}

fn asked_object(id: Option<&pb::CompositionId>) -> Result<CompositionId, Status> {
    let id = id.and_then(|id| uuid::Uuid::parse_str(&id.value).ok());
    id.map(CompositionId)
        .ok_or_else(|| Status::invalid_argument("an object's id is not a UUID"))
}

fn named_id(id: CompositionId) -> pb::CompositionId {
    pb::CompositionId {
        value: id.0.to_string(),
    }
}

pub(super) fn org_id_of(id: &str) -> Option<kiseki_common::ids::OrgId> {
    uuid::Uuid::parse_str(id)
        .ok()
        .map(kiseki_common::ids::OrgId)
}

/// What an access request asks for, checked. The tenant is the one that is
/// asked and whose trail records it, so the scope must be its own.
fn asked_access(
    req: &pb::AccessRequest,
) -> Result<(String, iam::AccessScope, String, iam::AccessLevel, u32), Status> {
    let tenant_id = req.tenant_id.as_ref().map_or("", |o| o.value.as_str());
    let Some(tenant) = org_id_of(tenant_id) else {
        return Err(Status::invalid_argument("tenant_id must be a tenant's id"));
    };
    let (scope, target) = match &req.scope {
        Some(pb::access_request::Scope::Namespace(ns)) => {
            (iam::AccessScope::Namespace, ns.value.clone())
        }
        Some(pb::access_request::Scope::Org(org)) if org_id_of(&org.value) != Some(tenant) => {
            return Err(Status::invalid_argument(
                "scope names a tenant other than tenant_id",
            ));
        }
        Some(pb::access_request::Scope::Org(org)) => (iam::AccessScope::Tenant, org.value.clone()),
        None => (iam::AccessScope::Tenant, String::new()),
    };
    // Unstated: read-only, for a day.
    let level = match req.access_level() {
        pb::AccessLevel::ReadWrite => iam::AccessLevel::ReadWrite,
        pb::AccessLevel::ReadOnly | pb::AccessLevel::Unspecified => iam::AccessLevel::ReadOnly,
    };
    let hours = match req.duration_hours {
        0 => 24,
        h if h > iam::MAX_ACCESS_HOURS => {
            return Err(Status::invalid_argument(format!(
                "duration_hours is at most {}",
                iam::MAX_ACCESS_HOURS
            )));
        }
        h => h,
    };
    // As `check_tenant` compares it.
    Ok((tenant.0.to_string(), scope, target, level, hours))
}

/// The policy something is created with, in words.
fn policy_text(tags: &[ComplianceTag], q: &Quota) -> String {
    format!(
        "compliance tags {tags:?}, quota {} bytes / {} iops / {} metadata ops",
        q.capacity_bytes, q.iops, q.metadata_ops_per_sec
    )
}

/// Who asked: the certificate identity the TLS interceptor read, or a
/// fixed marker on the plaintext development profile.
pub(super) fn control_actor<T>(req: &Request<T>) -> String {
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

fn proto_tags(tags: &[i32]) -> Result<Vec<ComplianceTag>, Status> {
    tags.iter()
        .map(|&t| match t {
            1 => Ok(ComplianceTag::Hipaa),
            2 => Ok(ComplianceTag::Gdpr),
            3 => Ok(ComplianceTag::RevFadp),
            4 => Ok(ComplianceTag::SwissResidency),
            // Dropped, it would leave the caller believing that it applies.
            _ => Err(Status::invalid_argument(format!(
                "unknown compliance tag {t}; nothing was created"
            ))),
        })
        .collect()
}

/// The inverse of [`proto_tags`].
fn tag_numbers(tags: &[ComplianceTag]) -> Vec<i32> {
    let known = tags.iter().filter_map(|tag| match tag {
        ComplianceTag::Hipaa => Some(1),
        ComplianceTag::Gdpr => Some(2),
        ComplianceTag::RevFadp => Some(3),
        ComplianceTag::SwissResidency => Some(4),
        // The API takes none of these.
        ComplianceTag::Custom(_) => None,
    });
    known.collect()
}

/// None but an empty one: nothing enforces a quota that a project or workload is created with
/// (`theorem-gaps.md` G62), and a tenant's is set with `SetQuota`. One that is taken here would
/// be believed.
#[allow(clippy::result_large_err)] // As every answer here.
fn proto_quota(q: Option<&pb::Quota>) -> Result<Quota, Status> {
    let limits = |q: &pb::Quota| [q.capacity_bytes, q.iops, q.metadata_ops_per_sec];
    if q.is_some_and(|q| limits(q).into_iter().flatten().any(|limit| limit != 0)) {
        return Err(Status::unimplemented(
            "nothing is created with a quota; a tenant's is set with SetQuota",
        ));
    }
    Ok(Quota {
        capacity_bytes: 0,
        iops: 0,
        metadata_ops_per_sec: 0,
    })
}

#[tonic::async_trait]
impl ControlService for ControlGrpc {
    async fn create_organization(
        &self,
        request: Request<pb::CreateOrganizationRequest>,
    ) -> Result<Response<pb::CreateOrganizationResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CreateOrganization");
        super::authz::require_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        let id = uuid::Uuid::new_v4().to_string();
        let org = Organization {
            id: id.clone(),
            name: req.name,
            compliance_tags: proto_tags(&req.compliance_tags)?,
            dedup_policy: DedupPolicy::CrossTenant,
            quota: proto_quota(req.quota.as_ref())?,
        };
        let action = ControlAuditAction::CreateTenancy {
            rpc: "CreateOrganization",
            id: id.clone(),
            tenant: org_id_of(&id),
            policy: policy_text(&org.compliance_tags, &org.quota),
        };
        let tenants = Arc::clone(&self.tenants);
        let recorder = Arc::clone(self.require_audit("organization")?);
        let registry = self.tenant_tags.clone();
        audited(recorder, actor, action, move || async move {
            // First, so that no organisation exists without its tags.
            if !org.compliance_tags.is_empty() {
                let (Some(registry), Some(id)) = (registry, org_id_of(&org.id)) else {
                    return Err(Status::failed_precondition(
                        "CreateOrganization: this node has no control plane to keep \
                         compliance tags in; nothing was created",
                    ));
                };
                registry.record_tags(id, &org.compliance_tags).await?;
            }
            tenants.create_org(org).map_err(|e| to_status(&e))
        })
        .await?;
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
        let actor = control_actor(&request);
        let req = request.into_inner();
        // No request names a project yet, so its tags would bind nothing.
        if !req.compliance_tags.is_empty() {
            return Err(Status::unimplemented(
                "CreateProject: compliance tags of a project are not enforced yet; tag the \
                 organisation or the namespace. Nothing was created",
            ));
        }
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
            compliance_tags: Vec::new(),
            quota: proto_quota(req.quota.as_ref())?,
        };
        let action = ControlAuditAction::CreateTenancy {
            rpc: "CreateProject",
            id: id.clone(),
            tenant: org_id_of(&proj.org_id),
            policy: policy_text(&proj.compliance_tags, &proj.quota),
        };
        let tenants = Arc::clone(&self.tenants);
        self.recorded("project", actor, action, move || {
            tenants.create_project(proj)
        })
        .await?;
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
        let actor = control_actor(&request);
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
            quota: proto_quota(req.quota.as_ref())?,
        };
        let action = ControlAuditAction::CreateTenancy {
            rpc: "CreateWorkload",
            id: id.clone(),
            tenant: org_id_of(&wl.org_id),
            policy: policy_text(&[], &wl.quota),
        };
        let tenants = Arc::clone(&self.tenants);
        self.recorded("workload", actor, action, move || {
            tenants.create_workload(wl)
        })
        .await?;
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
            compliance_tags: tag_numbers(&org.compliance_tags),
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
                compliance_tags: tag_numbers(&o.compliance_tags),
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
        let actor = control_actor(&request);
        let req = request.into_inner();
        let org_id = req
            .org_id
            .as_ref()
            .map(|o| o.value.clone())
            .unwrap_or_default();
        let id = uuid::Uuid::new_v4().to_string();
        let action = ControlAuditAction::CreateTenancy {
            rpc: "CreateNamespace",
            id: id.clone(),
            tenant: org_id_of(&org_id),
            policy: "no compliance tags".into(),
        };
        let ns = Namespace {
            id: id.clone(),
            org_id,
            project_id: String::new(),
            shard_id: String::new(),
            compliance_tags: vec![],
            read_only: false,
        };
        // Maintenance mode refuses here: the refusal is the recorded outcome.
        let namespaces = Arc::clone(&self.namespaces);
        self.recorded("namespace", actor, action, move || namespaces.create(ns))
            .await?;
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
        let actor = control_actor(&request);
        let req = request.into_inner();
        let requester = authenticated.unwrap_or_else(|| req.requester.clone());
        let id = uuid::Uuid::new_v4().to_string();
        let (tenant_id, scope, scope_target, level, hours) = asked_access(&req)?;
        let access_req = iam::AccessRequest::new(
            &id,
            &requester,
            &tenant_id,
            scope,
            &scope_target,
            level,
            hours,
        );
        // In the trail of the tenant whose data it asks for.
        let action = ControlAuditAction::RequestAccess {
            request_id: id.clone(),
            tenant: org_id_of(&tenant_id),
            scope: format!(
                "{:?} {:?} ({:?}, {hours} h)",
                access_req.scope, access_req.scope_target, access_req.access_level
            ),
        };
        let recorder = Arc::clone(self.require_audit("access request")?);
        let requests = Arc::clone(&self.access_requests);
        audited(recorder, actor, action, move || async move {
            requests.record(access_req).await
        })
        .await?;
        Ok(Response::new(pb::AccessRequestResponse { request_id: id }))
    }

    async fn approve_access(
        &self,
        request: Request<pb::ApproveAccessRequest>,
    ) -> Result<Response<pb::ApproveAccessResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ApproveAccess");
        let role = super::authz::extract_role(&request);
        let actor = control_actor(&request);
        self.answer_access(
            role,
            actor,
            request.into_inner().request_id,
            true,
            String::new(),
        )
        .await?;
        Ok(Response::new(pb::ApproveAccessResponse {}))
    }

    async fn deny_access(
        &self,
        request: Request<pb::DenyAccessRequest>,
    ) -> Result<Response<pb::DenyAccessResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.DenyAccess");
        let role = super::authz::extract_role(&request);
        let actor = control_actor(&request);
        let req = request.into_inner();
        self.answer_access(role, actor, req.request_id, false, req.reason)
            .await?;
        Ok(Response::new(pb::DenyAccessResponse {}))
    }

    async fn set_quota(
        &self,
        request: Request<pb::SetQuotaRequest>,
    ) -> Result<Response<pb::SetQuotaResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetQuota");
        self.change_quota(request).await
    }

    async fn get_tenant_usage(
        &self,
        request: Request<pb::GetTenantUsageRequest>,
    ) -> Result<Response<pb::GetTenantUsageResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetTenantUsage");
        self.tenant_usage(request).await
    }

    async fn list_quota_ceilings(
        &self,
        request: Request<pb::ListQuotaCeilingsRequest>,
    ) -> Result<Response<pb::ListQuotaCeilingsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListQuotaCeilings");
        self.quota_ceilings(request).await
    }

    /// UNIMPLEMENTED until compliance tags are stored (owner decision
    /// 2026-12-21), so that no admin believes that one is in force.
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
        // ADR-009 §4: the audit log's segments are freed whatever holds there are, so one on
        // them would not be kept. A hold on audit records is another thing.
        if scope.is_the_clusters_own() {
            return Err(Status::invalid_argument(
                "that is the audit log's own: no retention hold covers it, see \
                 `kiseki-admin operation-records hold`",
            ));
        }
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
        let action = ControlAuditAction::SetRetentionHold {
            tenant: self.hold_owner(&**registry, &hold.scope).await,
            hold: hold.clone(),
        };
        let registry = Arc::clone(registry);
        audited(Arc::clone(recorder), actor, action, move || async move {
            registry.set_hold(hold).await
        })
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
            let scope = registry.hold_scope(&req.hold_id).await;
            let tenant = match &scope {
                Some(s) => self.hold_owner(&**registry, s).await,
                None => None,
            };
            let action = ControlAuditAction::ReleaseRetentionHold {
                hold_id: req.hold_id.clone(),
                scope,
                tenant,
            };
            let registry = Arc::clone(registry);
            audited(Arc::clone(recorder), actor, action, move || async move {
                registry.release_hold(&req.hold_id).await
            })
            .await?;
        } else {
            self.retention
                .release_hold(&req.hold_id)
                .map_err(|e| to_status(&e))?;
        }
        Ok(Response::new(pb::ReleaseRetentionHoldResponse {}))
    }

    async fn create_access_key(
        &self,
        request: Request<pb::CreateAccessKeyRequest>,
    ) -> Result<Response<pb::CreateAccessKeyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CreateAccessKey");
        let tenant = super::authz::require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let recorder = Arc::clone(self.require_audit("CreateAccessKey")?);
        let registry = self.ready_access_keys().await?;
        let key = registry.prepare(tenant).await?;
        let action = ControlAuditAction::ChangeAccessKey {
            tenant,
            id: key.id.clone(),
            revoke: false,
        };
        let id = key.id.clone();
        let issued_ms = audited(recorder, actor, action, move || async move {
            registry.record(tenant, &id).await
        })
        .await?;
        Ok(Response::new(pb::CreateAccessKeyResponse {
            access_key: Some(pb::AccessKey {
                access_key_id: key.id,
                issued_ms,
            }),
            secret_access_key: key.secret.to_string(),
        }))
    }

    async fn list_access_keys(
        &self,
        request: Request<pb::ListAccessKeysRequest>,
    ) -> Result<Response<pb::ListAccessKeysResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListAccessKeys");
        let tenant = super::authz::require_tenant_admin(&request)?;
        let keys = self.ready_access_keys().await?.list(tenant).await?;
        let keys = keys.into_iter().map(|key| pb::AccessKey {
            access_key_id: key.id,
            issued_ms: key.issued_ms,
        });
        Ok(Response::new(pb::ListAccessKeysResponse {
            access_keys: keys.collect(),
        }))
    }

    async fn revoke_access_key(
        &self,
        request: Request<pb::RevokeAccessKeyRequest>,
    ) -> Result<Response<pb::RevokeAccessKeyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.RevokeAccessKey");
        let tenant = super::authz::require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let id = request.into_inner().access_key_id;
        if !crate::access_keys::is_access_key_id(&id) {
            // It may be a secret, pasted in the wrong place: not repeated.
            return Err(Status::invalid_argument(
                "access_key_id is not the id of an access key",
            ));
        }
        let recorder = Arc::clone(self.require_audit("RevokeAccessKey")?);
        let registry = self.ready_access_keys().await?;
        let action = ControlAuditAction::ChangeAccessKey {
            tenant,
            id: id.clone(),
            revoke: true,
        };
        audited(recorder, actor, action, move || async move {
            registry.revoke(tenant, &id).await
        })
        .await?;
        Ok(Response::new(pb::RevokeAccessKeyResponse {}))
    }

    async fn list_unnamed_objects(
        &self,
        request: Request<pb::ListUnnamedObjectsRequest>,
    ) -> Result<Response<pb::ListUnnamedObjectsResponse>, Status> {
        use crate::unnamed::MAX_LISTED;
        let _s = kiseki_tracing::span("ControlService.ListUnnamedObjects");
        let admin = super::authz::tenant_admin(&request)?;
        let objects = self.unnamed_objects()?;
        let req = request.into_inner();
        let namespace = asked_namespace(req.namespace_id.as_ref())?;
        let after = req.after.as_ref();
        let after = after.map(|id| asked_object(Some(id))).transpose()?;
        let limit = match usize::try_from(req.limit) {
            Ok(limit) if (1..MAX_LISTED).contains(&limit) => limit,
            _ => MAX_LISTED,
        };
        let mut listed = objects.list(&admin, namespace, after, limit + 1).await?;
        let more = listed.len() > limit;
        listed.truncate(limit);
        let listed = listed.into_iter().map(|object| pb::UnnamedObject {
            object_id: Some(named_id(object.id)),
            size_bytes: object.size,
            written_ms: object.written_ms,
            replaced: object.replaced,
        });
        Ok(Response::new(pb::ListUnnamedObjectsResponse {
            objects: listed.collect(),
            more,
        }))
    }

    async fn name_unnamed_object(
        &self,
        request: Request<pb::NameUnnamedObjectRequest>,
    ) -> Result<Response<pb::NameUnnamedObjectResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.NameUnnamedObject");
        let admin = super::authz::tenant_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        let namespace = asked_namespace(req.namespace_id.as_ref())?;
        let object = asked_object(req.object_id.as_ref())?;
        let name = req.name;
        if name.is_empty() {
            return Err(Status::invalid_argument("name is missing"));
        }
        let recorder = Arc::clone(self.require_audit("NameUnnamedObject")?);
        let objects = self.unnamed_objects()?;
        let action = ControlAuditAction::ChangeUnnamedObject {
            tenant: admin.tenant(),
            namespace,
            object,
            remove: false,
        };
        let (made, old_removed) = audited(recorder, actor, action, move || async move {
            objects.name(&admin, namespace, object, name).await
        })
        .await?;
        Ok(Response::new(pb::NameUnnamedObjectResponse {
            object_id: Some(named_id(made)),
            old_removed,
        }))
    }

    async fn remove_unnamed_object(
        &self,
        request: Request<pb::RemoveUnnamedObjectRequest>,
    ) -> Result<Response<pb::RemoveUnnamedObjectResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.RemoveUnnamedObject");
        let admin = super::authz::tenant_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        let namespace = asked_namespace(req.namespace_id.as_ref())?;
        let object = asked_object(req.object_id.as_ref())?;
        let recorder = Arc::clone(self.require_audit("RemoveUnnamedObject")?);
        let objects = self.unnamed_objects()?;
        let action = ControlAuditAction::ChangeUnnamedObject {
            tenant: admin.tenant(),
            namespace,
            object,
            remove: true,
        };
        let kept_until = audited(recorder, actor, action, move || async move {
            objects.remove(&admin, namespace, object).await
        })
        .await?;
        Ok(Response::new(pb::RemoveUnnamedObjectResponse {
            kept_until_ms: kept_until.unwrap_or(0),
        }))
    }

    async fn get_namespace_rights(
        &self,
        request: Request<pb::GetNamespaceRightsRequest>,
    ) -> Result<Response<pb::GetNamespaceRightsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetNamespaceRights");
        self.namespace_rights(request).await
    }

    async fn set_namespace_rights(
        &self,
        request: Request<pb::SetNamespaceRightsRequest>,
    ) -> Result<Response<pb::SetNamespaceRightsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetNamespaceRights");
        self.change_namespace_rights(request).await
    }

    async fn get_namespace_policy(
        &self,
        request: Request<pb::GetNamespacePolicyRequest>,
    ) -> Result<Response<pb::GetNamespacePolicyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetNamespacePolicy");
        self.namespace_policy(request).await
    }

    async fn set_namespace_policy(
        &self,
        request: Request<pb::SetNamespacePolicyRequest>,
    ) -> Result<Response<pb::SetNamespacePolicyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetNamespacePolicy");
        self.change_namespace_policy(request).await
    }

    async fn get_tenant_rights(
        &self,
        request: Request<pb::GetTenantRightsRequest>,
    ) -> Result<Response<pb::GetTenantRightsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetTenantRights");
        self.tenant_rights(request).await
    }

    async fn set_tenant_rights(
        &self,
        request: Request<pb::SetTenantRightsRequest>,
    ) -> Result<Response<pb::SetTenantRightsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetTenantRights");
        self.change_tenant_rights(request).await
    }

    async fn get_longest_read_pin(
        &self,
        request: Request<pb::GetLongestReadPinRequest>,
    ) -> Result<Response<pb::GetLongestReadPinResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetLongestReadPin");
        self.longest_pin(request).await
    }

    async fn set_longest_read_pin(
        &self,
        request: Request<pb::SetLongestReadPinRequest>,
    ) -> Result<Response<pb::SetLongestReadPinResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetLongestReadPin");
        self.set_longest_pin(request).await
    }

    async fn get_kept_shards(
        &self,
        request: Request<pb::GetKeptShardsRequest>,
    ) -> Result<Response<pb::GetKeptShardsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetKeptShards");
        self.shards_kept(request).await
    }

    async fn keep_shards(
        &self,
        request: Request<pb::KeepShardsRequest>,
    ) -> Result<Response<pb::KeepShardsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.KeepShards");
        self.keep_shards_of(request).await
    }

    async fn get_shard_bounds(
        &self,
        request: Request<pb::GetShardBoundsRequest>,
    ) -> Result<Response<pb::GetShardBoundsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetShardBounds");
        self.shard_bounds(request).await
    }

    async fn set_shard_bounds(
        &self,
        request: Request<pb::SetShardBoundsRequest>,
    ) -> Result<Response<pb::SetShardBoundsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetShardBounds");
        self.change_shard_bounds(request).await
    }

    async fn make_bucket(
        &self,
        request: Request<pb::MakeBucketRequest>,
    ) -> Result<Response<pb::MakeBucketResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.MakeBucket");
        self.bucket_made(request).await
    }

    async fn get_compression(
        &self,
        request: Request<pb::GetCompressionRequest>,
    ) -> Result<Response<pb::GetCompressionResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetCompression");
        self.compression_of(request).await
    }

    async fn set_compression(
        &self,
        request: Request<pb::SetCompressionRequest>,
    ) -> Result<Response<pb::SetCompressionResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetCompression");
        self.turn_compression(request).await
    }

    async fn get_crypto_boundary(
        &self,
        request: Request<pb::GetCryptoBoundaryRequest>,
    ) -> Result<Response<pb::GetCryptoBoundaryResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetCryptoBoundary");
        self.crypto_boundary_of(request).await
    }

    async fn set_crypto_boundary(
        &self,
        request: Request<pb::SetCryptoBoundaryRequest>,
    ) -> Result<Response<pb::SetCryptoBoundaryResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetCryptoBoundary");
        self.change_crypto_boundary(request).await
    }

    async fn get_advisory_policy(
        &self,
        request: Request<pb::GetAdvisoryPolicyRequest>,
    ) -> Result<Response<pb::GetAdvisoryPolicyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetAdvisoryPolicy");
        self.advisory_policy(request).await
    }

    async fn set_advisory_state(
        &self,
        request: Request<pb::SetAdvisoryStateRequest>,
    ) -> Result<Response<pb::SetAdvisoryStateResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetAdvisoryState");
        self.change_advisory_state(request).await
    }

    async fn set_advisory_limits(
        &self,
        request: Request<pb::SetAdvisoryLimitsRequest>,
    ) -> Result<Response<pb::SetAdvisoryLimitsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetAdvisoryLimits");
        self.change_advisory_limits(request).await
    }

    async fn set_advisory_bounds(
        &self,
        request: Request<pb::SetAdvisoryBoundsRequest>,
    ) -> Result<Response<pb::SetAdvisoryBoundsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetAdvisoryBounds");
        self.change_advisory_bounds(request).await
    }

    async fn fill_proposed_key(
        &self,
        request: Request<pb::FillProposedKeyRequest>,
    ) -> Result<Response<pb::ProposedKeyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.FillProposedKey");
        self.fill_own(request).await
    }

    async fn check_proposed_key(
        &self,
        request: Request<pb::CheckProposedKeyRequest>,
    ) -> Result<Response<pb::ProposedKeyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.CheckProposedKey");
        self.check_own(request).await
    }

    async fn record_key_share(
        &self,
        request: Request<pb::RecordKeyShareRequest>,
    ) -> Result<Response<pb::RecordKeyShareResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.RecordKeyShare");
        self.record_own(request).await
    }

    async fn get_own_key_at_node(
        &self,
        request: Request<pb::GetOwnKeyAtNodeRequest>,
    ) -> Result<Response<pb::GetOwnKeyAtNodeResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetOwnKeyAtNode");
        self.own_key_seen(request).await
    }

    async fn get_cache_policy(
        &self,
        request: Request<pb::GetCachePolicyRequest>,
    ) -> Result<Response<pb::GetCachePolicyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetCachePolicy");
        self.cache_policy(request).await
    }

    async fn set_cache_policy(
        &self,
        request: Request<pb::SetCachePolicyRequest>,
    ) -> Result<Response<pb::SetCachePolicyResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetCachePolicy");
        self.change_cache_policy(request).await
    }

    async fn get_operation_records(
        &self,
        request: Request<pb::GetOperationRecordsRequest>,
    ) -> Result<Response<pb::GetOperationRecordsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetOperationRecords");
        self.records_settings(request).await
    }

    async fn set_operation_records(
        &self,
        request: Request<pb::SetOperationRecordsRequest>,
    ) -> Result<Response<pb::SetOperationRecordsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetOperationRecords");
        self.change_records(request).await
    }

    type ReadOperationRecordsStream = crate::operation_records::Parts;

    async fn read_operation_records(
        &self,
        request: Request<pb::ReadOperationRecordsRequest>,
    ) -> Result<Response<Self::ReadOperationRecordsStream>, Status> {
        let _s = kiseki_tracing::span("ControlService.ReadOperationRecords");
        self.read_records(request).await
    }

    async fn get_record_limits(
        &self,
        request: Request<pb::GetRecordLimitsRequest>,
    ) -> Result<Response<pb::GetRecordLimitsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetRecordLimits");
        self.record_limits(request).await
    }

    async fn set_record_limits(
        &self,
        request: Request<pb::SetRecordLimitsRequest>,
    ) -> Result<Response<pb::SetRecordLimitsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetRecordLimits");
        self.change_record_limits(request).await
    }

    async fn get_record_hold(
        &self,
        request: Request<pb::GetRecordHoldRequest>,
    ) -> Result<Response<pb::RecordHold>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetRecordHold");
        self.record_hold(request).await
    }

    async fn set_record_hold(
        &self,
        request: Request<pb::SetRecordHoldRequest>,
    ) -> Result<Response<pb::RecordHold>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetRecordHold");
        self.change_record_hold(request).await
    }

    async fn get_record_pipeline(
        &self,
        request: Request<pb::GetRecordPipelineRequest>,
    ) -> Result<Response<pb::RecordPipeline>, Status> {
        let _s = kiseki_tracing::span("ControlService.GetRecordPipeline");
        self.record_pipeline(request).await
    }

    async fn set_record_pipeline(
        &self,
        request: Request<pb::SetRecordPipelineRequest>,
    ) -> Result<Response<pb::RecordPipeline>, Status> {
        let _s = kiseki_tracing::span("ControlService.SetRecordPipeline");
        self.change_record_pipeline(request).await
    }

    type FetchOperationRecordsStream = crate::operation_records::Parts;

    async fn fetch_operation_records(
        &self,
        request: Request<pb::FetchOperationRecordsRequest>,
    ) -> Result<Response<Self::FetchOperationRecordsStream>, Status> {
        let _s = kiseki_tracing::span("ControlService.FetchOperationRecords");
        self.fetch_records(request).await
    }

    async fn confirm_operation_records(
        &self,
        request: Request<pb::ConfirmOperationRecordsRequest>,
    ) -> Result<Response<pb::ConfirmOperationRecordsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ConfirmOperationRecords");
        self.confirm_records(request).await
    }

    async fn give_up_records(
        &self,
        request: Request<pb::GiveUpRecordsRequest>,
    ) -> Result<Response<pb::GiveUpRecordsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.GiveUpRecords");
        self.give_records_up(request).await
    }

    async fn list_waiting_records(
        &self,
        request: Request<pb::ListWaitingRecordsRequest>,
    ) -> Result<Response<pb::ListWaitingRecordsResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListWaitingRecords");
        self.waiting_records(request).await
    }

    async fn list_identity_providers(
        &self,
        request: Request<pb::ListIdentityProvidersRequest>,
    ) -> Result<Response<pb::ListIdentityProvidersResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ListIdentityProviders");
        self.identity_providers(request).await
    }

    async fn change_identity_providers(
        &self,
        request: Request<pb::ChangeIdentityProvidersRequest>,
    ) -> Result<Response<pb::ChangeIdentityProvidersResponse>, Status> {
        let _s = kiseki_tracing::span("ControlService.ChangeIdentityProviders");
        self.change_providers(request).await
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
        let actor = control_actor(&request);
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
        let action = ControlAuditAction::RegisterPeer {
            site: peer.site_id.clone(),
            endpoint: peer.endpoint.clone(),
        };
        let federation = Arc::clone(&self.federation);
        self.recorded("peer registration", actor, action, move || {
            federation.register(peer)
        })
        .await?;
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
        let actor = control_actor(&request);
        let req = request.into_inner();
        // A shard goes over the storage admin API. A request for less was once applied to all.
        match req.scope {
            None | Some(pb::set_maintenance_mode_request::Scope::ClusterWide(true)) => {}
            Some(_) => {
                return Err(Status::invalid_argument(
                    "SetMaintenanceMode is for the whole cluster; StorageAdminService.SetShardMaintenance is for one shard",
                ))
            }
        }
        let enabled = req.enabled;
        let recorder = Arc::clone(self.require_audit("SetMaintenanceMode")?);
        let kept = self.maintenance.as_ref().ok_or_else(|| {
            Status::failed_precondition(
                "a server without a control-plane group has no maintenance mode: stop its clients",
            )
        })?;
        let kept = Arc::clone(kept);
        kept.ready().await?;
        let action = ControlAuditAction::SetMaintenanceMode { enabled };
        audited(recorder, actor, action, move || async move {
            kept.turn(enabled).await
        })
        .await?;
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

    pub(super) struct NoAudit;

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

    /// @lemma I-C2b. The segments of the audit log are freed under any hold (ADR-009 §4), so
    /// nobody may believe that one keeps them.
    #[tokio::test]
    async fn a_hold_on_the_clusters_own_is_refused() {
        use pb::set_retention_hold_request::Scope;
        let rec = Arc::new(Recorder::default());
        let registry = Arc::clone(&rec) as Arc<dyn crate::retention::RetentionHoldRegistry>;
        let svc = ControlGrpc::new(Arc::new(TenantStore::new()))
            .with_hold_registry(registry)
            .with_audit_recorder(Arc::new(NoAudit));
        let own = uuid::Uuid::max();
        let namespace = |value: String| Scope::NamespaceId(pb::NamespaceId { value });
        let scopes = [
            Scope::OrgId(pb::OrgId {
                value: own.to_string(),
            }),
            namespace(own.to_string()),
            namespace(own.simple().to_string().to_uppercase()),
        ];
        for scope in scopes {
            let hold = admin(Request::new(pb::SetRetentionHoldRequest {
                hold_id: "h".to_owned(),
                scope: Some(scope),
                ttl_seconds: 0,
                reason: String::new(),
            }));
            let refused = svc.set_retention_hold(hold).await.expect_err("refused");
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused}");
        }
        assert!(rec.set.lock().unwrap().is_empty());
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
    use crate::control_audit::{AuditPhase, ControlAuditRecorder};
    use crate::retention::{DurableHold, DurableHoldScope, RetentionHoldRegistry};
    use kiseki_common::ids::OrgId;

    /// Who owns the namespace "trials", on which every hold here is.
    const TRIALS_OWNER: OrgId = OrgId(uuid::Uuid::from_u128(7));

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
                ControlAuditAction::SetRetentionHold { hold, tenant } => {
                    assert_eq!(*tenant, Some(TRIALS_OWNER));
                    format!("set {}", hold.hold_id)
                }
                ControlAuditAction::ReleaseRetentionHold {
                    hold_id,
                    scope,
                    tenant,
                } => {
                    assert_eq!(*tenant, Some(TRIALS_OWNER));
                    format!("release {hold_id} {scope:?}")
                }
                ControlAuditAction::CreateNamespace { namespace_id, .. } => {
                    format!("create namespace {namespace_id}")
                }
                other => format!("{other:?}"),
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
        async fn hold_tenant(&self, scope: &DurableHoldScope) -> Option<OrgId> {
            matches!(scope, DurableHoldScope::Namespace(n) if n == "trials").then_some(TRIALS_OWNER)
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
    /// UNIMPLEMENTED, not OK, so no admin believes a compliance
    /// tag is in force (the D26a-iii 501 precedent). Authorization still
    /// comes first.
    #[tokio::test]
    async fn compliance_tags_are_unimplemented_not_silently_ok() {
        let s = svc(&Arc::new(Trail::default()));
        let org = || pb::OrgId {
            value: "org-1".to_owned(),
        };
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
            .set_compliance_tags(Request::new(pb::SetComplianceTagsRequest {
                scope: Some(pb::set_compliance_tags_request::Scope::OrgId(org())),
                tags: Vec::new(),
            }))
            .await
            .expect_err("no role");
        assert_ne!(err.code(), tonic::Code::Unimplemented, "{err:?}");
    }

    /// Nothing enforces the quota of a project or a workload (G62), so nothing is created with a quota that would be believed.
    #[tokio::test]
    async fn nothing_is_created_with_a_quota() {
        let trail = Arc::new(Trail::default());
        let s = svc(&trail);
        let quota = |iops| {
            Some(pb::Quota {
                iops: Some(iops),
                ..Default::default()
            })
        };
        let of = pb::CreateOrganizationRequest {
            quota: quota(1),
            ..Default::default()
        };
        let org = s.create_organization(as_alice(Request::new(of))).await;
        let of = pb::CreateProjectRequest {
            quota: quota(1),
            ..Default::default()
        };
        let project = s.create_project(as_alice(Request::new(of))).await;
        let of = pb::CreateWorkloadRequest {
            quota: quota(1),
            ..Default::default()
        };
        let workload = s.create_workload(as_alice(Request::new(of))).await;
        for refused in [org.err(), project.err(), workload.err()] {
            let refused = refused.expect("taken");
            assert_eq!(refused.code(), tonic::Code::Unimplemented, "{refused:?}");
            assert!(refused.message().contains("quota"), "{refused:?}");
        }
        assert!(trail.log.lock().unwrap().is_empty());

        let of = pb::CreateOrganizationRequest {
            name: "none".into(),
            quota: quota(0),
            ..Default::default()
        };
        let org = s.create_organization(as_alice(Request::new(of))).await;
        org.expect("an empty quota promises nothing");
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
                "audit CN=ops-alice set lit-1 Refused(\"Unavailable; the server's log says why\")",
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
                "audit CN=ops-alice release lit-1 Some(Namespace(\"trials\")) Refused(\"Unavailable; the server's log says why\")",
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

    /// A namespace this service created is its org's, though no shard map
    /// has it.
    #[tokio::test]
    async fn a_hold_on_a_control_service_namespace_is_its_orgs() {
        let s = svc(&Arc::new(Trail::default()));
        let org = OrgId(uuid::Uuid::from_u128(8));
        s.namespaces
            .create(crate::namespace::Namespace {
                id: "lab".into(),
                org_id: org.0.to_string(),
                project_id: String::new(),
                shard_id: String::new(),
                compliance_tags: Vec::new(),
                read_only: false,
            })
            .unwrap();
        let owner = |ns: &str| DurableHoldScope::Namespace(ns.to_owned());
        let registry = Trail::default();
        assert_eq!(s.hold_owner(&registry, &owner("lab")).await, Some(org));
        assert_eq!(
            s.hold_owner(&registry, &owner("trials")).await,
            Some(TRIALS_OWNER)
        );
        assert_eq!(s.hold_owner(&registry, &owner("nowhere")).await, None);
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

    /// Every action that must be recorded can be.
    fn recording() -> ControlGrpc {
        ControlGrpc::new(Arc::new(TenantStore::new()))
            .with_audit_recorder(Arc::new(super::retention_hold_tests::NoAudit))
    }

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
        let svc = recording();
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
        let svc = recording();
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
        let svc = recording();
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
        let recorded = svc.access_requests.get(&id).await.map(|r| r.requester_id);
        assert_eq!(recorded.as_deref(), Some("CN=alice"));
    }
}

/// I-A7: the remaining audited actions on `ControlService`, route (a).
#[cfg(test)]
pub(super) mod action_audit_tests {
    use super::super::authz::{AuthenticatedIdentity, AuthenticatedRole, CallerRole};
    use super::*;
    use crate::control_audit::{AuditPhase, ControlAuditRecorder};
    use kiseki_common::ids::OrgId;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    #[derive(Default)]
    pub(in crate::grpc) struct Trail {
        pub(in crate::grpc) down: AtomicBool,
        pub(in crate::grpc) seen: Mutex<Vec<(String, ControlAuditAction, AuditPhase)>>,
    }

    #[tonic::async_trait]
    impl ControlAuditRecorder for Trail {
        async fn commit(
            &self,
            actor: &str,
            action: &ControlAuditAction,
            phase: &AuditPhase,
        ) -> Result<(), Status> {
            if self.down.load(Ordering::SeqCst) {
                return Err(Status::unavailable("no quorum"));
            }
            self.seen
                .lock()
                .unwrap()
                .push((actor.to_owned(), action.clone(), phase.clone()));
            Ok(())
        }
    }

    impl Trail {
        /// The one action recorded since the last call, which must have
        /// been requested and then applied, by `actor`.
        pub(in crate::grpc) fn one(&self, actor: &str) -> ControlAuditAction {
            let seen = std::mem::take(&mut *self.seen.lock().unwrap());
            assert_eq!(seen.len(), 2, "{seen:?}");
            assert_eq!(seen[0].2, AuditPhase::Requested);
            assert_eq!(seen[1].2, AuditPhase::Applied);
            assert!(seen.iter().all(|r| r.0 == actor), "{seen:?}");
            assert_eq!(seen[0].1, seen[1].1);
            seen[0].1.clone()
        }
    }

    pub(in crate::grpc) const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

    pub(in crate::grpc) fn by<T>(role: CallerRole, name: &str, body: T) -> Request<T> {
        let mut req = Request::new(body);
        req.extensions_mut().insert(AuthenticatedRole(role));
        req.extensions_mut()
            .insert(AuthenticatedIdentity(name.to_owned()));
        req
    }

    fn alice<T>(body: T) -> Request<T> {
        by(CallerRole::ClusterAdmin, "CN=alice", body)
    }

    pub(in crate::grpc) fn fixture() -> (ControlGrpc, Arc<Trail>) {
        let trail = Arc::new(Trail::default());
        let svc = ControlGrpc::new(Arc::new(TenantStore::new()))
            .with_audit_recorder(Arc::clone(&trail) as Arc<dyn ControlAuditRecorder>);
        (svc, trail)
    }

    fn ask() -> Request<pb::AccessRequest> {
        alice(pb::AccessRequest {
            tenant_id: Some(pb::OrgId {
                value: TENANT.0.to_string(),
            }),
            ..Default::default()
        })
    }

    fn approve(id: &str) -> Request<pb::ApproveAccessRequest> {
        by(
            CallerRole::Tenant(TENANT),
            "tenant t admin CN=bob",
            pb::ApproveAccessRequest {
                request_id: id.to_owned(),
                ..Default::default()
            },
        )
    }

    fn deny(id: &str) -> Request<pb::DenyAccessRequest> {
        by(
            CallerRole::Tenant(TENANT),
            "tenant t admin CN=bob",
            pb::DenyAccessRequest {
                request_id: id.to_owned(),
                reason: "not needed".into(),
                ..Default::default()
            },
        )
    }

    async fn asked(svc: &ControlGrpc) -> String {
        svc.request_access(ask())
            .await
            .expect("asked")
            .into_inner()
            .request_id
    }

    #[tokio::test]
    async fn an_access_request_and_its_answer_are_recorded_for_the_tenant() {
        let (svc, trail) = fixture();
        for granted in [true, false] {
            let id = asked(&svc).await;
            let ControlAuditAction::RequestAccess {
                request_id, tenant, ..
            } = trail.one("CN=alice")
            else {
                panic!("not a request")
            };
            assert_eq!((request_id, tenant), (id.clone(), Some(TENANT)));

            if granted {
                svc.approve_access(approve(&id)).await.expect("approved");
            } else {
                svc.deny_access(deny(&id)).await.expect("denied");
            }
            assert_eq!(
                trail.one("tenant t admin CN=bob"),
                ControlAuditAction::AnswerAccess {
                    request_id: id.clone(),
                    tenant: Some(TENANT),
                    requester: "CN=alice".into(),
                    approve: granted,
                    reason: if granted { "" } else { "not needed" }.into(),
                }
            );
            // The other answer attempts nothing; the same one again succeeds
            // and is recorded, since the first reply may have been lost.
            if granted {
                svc.deny_access(deny(&id)).await.expect_err("changed");
                assert!(trail.seen.lock().unwrap().is_empty());
                svc.approve_access(approve(&id)).await.expect("again");
            } else {
                svc.approve_access(approve(&id)).await.expect_err("changed");
                assert!(trail.seen.lock().unwrap().is_empty());
                svc.deny_access(deny(&id)).await.expect("again");
            }
            let _ = trail.one("tenant t admin CN=bob");
        }
    }

    /// The tenant answers what the record says was asked, and only for
    /// itself.
    #[tokio::test]
    async fn an_access_request_is_recorded_as_stored_or_refused() {
        use pb::access_request::Scope;
        let (svc, trail) = fixture();
        let kept = Arc::new(iam::LocalAccessRequests::default());
        let svc = svc.with_access_requests(Arc::clone(&kept) as _);
        let asks = |tenant: &str, scope, level: pb::AccessLevel, hours| {
            alice(pb::AccessRequest {
                tenant_id: Some(pb::OrgId {
                    value: tenant.to_owned(),
                }),
                scope,
                access_level: level.into(),
                duration_hours: hours,
                ..Default::default()
            })
        };
        let t = TENANT.0.to_string();
        let ns = Scope::Namespace(pb::NamespaceId { value: "ns".into() });
        for (scope, level, hours, text, stored) in [
            (
                Some(ns),
                pb::AccessLevel::ReadWrite,
                2,
                "Namespace \"ns\" (ReadWrite, 2 h)",
                (iam::AccessLevel::ReadWrite, 2),
            ),
            (
                None,
                pb::AccessLevel::Unspecified,
                0,
                "Tenant \"\" (ReadOnly, 24 h)",
                (iam::AccessLevel::ReadOnly, 24),
            ),
        ] {
            let id = svc
                .request_access(asks(&t, scope, level, hours))
                .await
                .expect("asked")
                .into_inner()
                .request_id;
            let ControlAuditAction::RequestAccess { scope, .. } = trail.one("CN=alice") else {
                panic!("not a request")
            };
            assert_eq!(scope, text);
            let got = svc.access_requests.get(&id).await.expect("kept");
            assert_eq!((got.access_level, got.duration_hours), stored);
        }
        let other = Scope::Org(pb::OrgId {
            value: uuid::Uuid::from_u128(8).to_string(),
        });
        for bad in [
            asks(&t, Some(other), pb::AccessLevel::ReadOnly, 1),
            asks("org-pharma", None, pb::AccessLevel::ReadOnly, 1),
            asks(&t, None, pb::AccessLevel::ReadOnly, 721),
        ] {
            let err = svc.request_access(bad).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument);
        }
        assert_eq!(kept.count(), 2);
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    /// It used to switch the whole store and say nothing.
    #[tokio::test]
    async fn maintenance_mode_for_one_shard_is_refused() {
        use pb::set_maintenance_mode_request::Scope;
        let (svc, trail) = fixture();
        let kept = Arc::new(Turned::default());
        let svc = svc.with_maintenance(Arc::clone(&kept) as _);
        let shard = Scope::ShardId(pb::ShardId { value: "s".into() });
        for scope in [shard, Scope::ClusterWide(false)] {
            let err = svc
                .set_maintenance_mode(alice(pb::SetMaintenanceModeRequest {
                    scope: Some(scope),
                    enabled: true,
                }))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument);
        }
        assert_eq!(kept.turned(), [false; 0]);
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    #[derive(Default)]
    struct Turned {
        follows: std::sync::atomic::AtomicBool,
        to: std::sync::Mutex<Vec<bool>>,
    }

    impl Turned {
        fn turned(&self) -> Vec<bool> {
            self.to.lock().unwrap().clone()
        }
    }

    #[tonic::async_trait]
    impl ClusterMaintenance for Turned {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            let leads = !self.follows.load(Ordering::SeqCst);
            leads.then_some(()).ok_or_else(not_leader)
        }

        async fn turn(&self, on: bool) -> Result<(), Status> {
            self.to.lock().unwrap().push(on);
            Ok(())
        }
    }

    /// `I-O6`, ADR-025 W1: the leader sets it. A server that has no control plane says so, and one
    /// that does not lead names nobody in the audit log.
    #[tokio::test]
    async fn maintenance_is_set_at_the_leader() {
        let ask = || {
            alice(pb::SetMaintenanceModeRequest {
                enabled: true,
                ..Default::default()
            })
        };
        let (svc, trail) = fixture();
        let alone = svc.set_maintenance_mode(ask()).await.unwrap_err();
        assert_eq!(alone.code(), tonic::Code::FailedPrecondition);
        let kept = Arc::new(Turned::default());
        let svc = svc.with_maintenance(Arc::clone(&kept) as _);
        kept.follows.store(true, Ordering::SeqCst);
        let follows = svc.set_maintenance_mode(ask()).await.unwrap_err();
        assert!(follows.message().contains(crate::access_keys::NOT_LEADER));
        assert!(kept.turned().is_empty() && trail.seen.lock().unwrap().is_empty());
        kept.follows.store(false, Ordering::SeqCst);
        svc.set_maintenance_mode(ask()).await.expect("set");
        assert_eq!(kept.turned(), [true]);
    }

    #[tokio::test]
    async fn peers_maintenance_and_tenancy_policy_are_recorded() {
        let (svc, trail) = fixture();
        let kept = Arc::new(Turned::default());
        let svc = svc.with_maintenance(Arc::clone(&kept) as _);
        svc.register_peer(alice(pb::RegisterPeerRequest {
            site_name: "site-b".into(),
            endpoint: "https://b:9".into(),
        }))
        .await
        .expect("registered");
        assert_eq!(
            trail.one("CN=alice"),
            ControlAuditAction::RegisterPeer {
                site: "site-b".into(),
                endpoint: "https://b:9".into(),
            }
        );
        svc.set_maintenance_mode(alice(pb::SetMaintenanceModeRequest {
            enabled: true,
            ..Default::default()
        }))
        .await
        .expect("entered");
        assert_eq!(kept.turned(), [true]);
        assert_eq!(
            trail.one("CN=alice"),
            ControlAuditAction::SetMaintenanceMode { enabled: true }
        );
        svc.set_maintenance_mode(alice(pb::SetMaintenanceModeRequest {
            enabled: false,
            ..Default::default()
        }))
        .await
        .expect("left");
        let _ = trail.one("CN=alice");

        let svc = svc.with_tenant_tags(Arc::new(Tags::default()));
        let org = svc
            .create_organization(alice(pb::CreateOrganizationRequest {
                name: "acme".into(),
                compliance_tags: vec![1],
                ..Default::default()
            }))
            .await
            .expect("created")
            .into_inner()
            .org_id
            .unwrap();
        let ControlAuditAction::CreateTenancy {
            rpc,
            tenant,
            policy,
            ..
        } = trail.one("CN=alice")
        else {
            panic!("not a creation")
        };
        assert_eq!(rpc, "CreateOrganization");
        assert_eq!(tenant, org_id_of(&org.value));
        assert!(policy.contains("Hipaa"), "{policy}");

        let project = svc
            .create_project(alice(pb::CreateProjectRequest {
                org_id: Some(org.clone()),
                name: "p".into(),
                ..Default::default()
            }))
            .await
            .expect("created")
            .into_inner()
            .project_id;
        let ControlAuditAction::CreateTenancy { rpc, .. } = trail.one("CN=alice") else {
            panic!("not a creation")
        };
        assert_eq!(rpc, "CreateProject");
        svc.create_workload(alice(pb::CreateWorkloadRequest {
            org_id: Some(org),
            project_id: project,
            name: "w".into(),
            ..Default::default()
        }))
        .await
        .expect("created");
        let _ = trail.one("CN=alice");
    }

    /// Tags as they were recorded; refuses while `down`.
    #[derive(Default)]
    struct Tags {
        kept: std::sync::Mutex<Vec<(kiseki_common::ids::OrgId, Vec<ComplianceTag>)>>,
        down: bool,
    }

    #[tonic::async_trait]
    impl crate::tenant::TenantTagRegistry for Tags {
        async fn record_tags(
            &self,
            org: kiseki_common::ids::OrgId,
            tags: &[ComplianceTag],
        ) -> Result<(), Status> {
            if self.down {
                return Err(Status::unavailable("down"));
            }
            self.kept.lock().unwrap().push((org, tags.to_vec()));
            Ok(())
        }
    }

    /// I-K9: an organisation exists only once its tags are kept where every
    /// node reads them; a tag that nothing would follow is refused.
    #[tokio::test]
    async fn no_organisation_is_created_without_its_tags() {
        use tonic::Code;
        let ask = |tags: &[i32]| {
            alice(pb::CreateOrganizationRequest {
                name: "acme".into(),
                compliance_tags: tags.to_vec(),
                ..Default::default()
            })
        };
        let refused = |svc: ControlGrpc, tags: Vec<i32>| async move {
            let code = svc
                .create_organization(ask(&tags))
                .await
                .unwrap_err()
                .code();
            assert!(svc.tenants.list_orgs().is_empty());
            code
        };
        let down = Tags {
            down: true,
            ..Tags::default()
        };
        let with = |tags: Tags| fixture().0.with_tenant_tags(Arc::new(tags));
        assert_eq!(
            refused(fixture().0, vec![1]).await,
            Code::FailedPrecondition
        );
        assert_eq!(refused(with(down), vec![1]).await, Code::Unavailable);
        assert_eq!(
            refused(with(Tags::default()), vec![1, 9]).await,
            Code::InvalidArgument
        );

        let tags = Arc::new(Tags::default());
        let svc = fixture().0.with_tenant_tags(Arc::clone(&tags) as _);
        let org = svc.create_organization(ask(&[1])).await.expect("created");
        let id = org.into_inner().org_id.unwrap();
        let kept = tags.kept.lock().unwrap().clone();
        assert_eq!(
            kept,
            [(org_id_of(&id.value).unwrap(), vec![ComplianceTag::Hipaa])]
        );

        let shown = svc
            .get_organization(alice(pb::GetOrganizationRequest {
                org_id: Some(id.clone()),
            }))
            .await
            .expect("known");
        assert_eq!(shown.into_inner().compliance_tags, [1]);

        let project = alice(pb::CreateProjectRequest {
            org_id: Some(id),
            name: "p".into(),
            compliance_tags: vec![2],
            ..Default::default()
        });
        let refused = svc.create_project(project).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unimplemented);
    }

    /// Maintenance mode refuses new namespaces. The refusal is recorded, as a
    /// creation is (I-A7, a policy-enforcement denial).
    #[tokio::test]
    async fn a_namespace_refused_in_maintenance_is_recorded() {
        let (svc, trail) = fixture();
        let ask = || {
            alice(pb::CreateNamespaceRequest {
                org_id: Some(pb::OrgId {
                    value: TENANT.0.to_string(),
                }),
                ..Default::default()
            })
        };
        svc.create_namespace(ask()).await.expect("created");
        let ControlAuditAction::CreateTenancy { rpc, tenant, .. } = trail.one("CN=alice") else {
            panic!("not a creation")
        };
        assert_eq!((rpc, tenant), ("CreateNamespace", Some(TENANT)));

        svc.namespaces.set_read_only(true);
        svc.create_namespace(ask()).await.expect_err("read-only");
        let seen = std::mem::take(&mut *trail.seen.lock().unwrap());
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0].2, AuditPhase::Requested);
        assert!(matches!(seen[1].2, AuditPhase::Refused(_)), "{seen:?}");

        svc.namespaces.set_read_only(false);
        trail.down.store(true, Ordering::SeqCst);
        let before = svc.namespaces.list().len();
        let e = svc.create_namespace(ask()).await.expect_err("unrecorded");
        assert_eq!(e.code(), tonic::Code::Unavailable);
        assert_eq!(svc.namespaces.list().len(), before);
    }

    /// Route (a): what the audit log cannot record does not happen.
    #[tokio::test]
    async fn an_action_the_audit_log_cannot_record_is_not_taken() {
        let (svc, trail) = fixture();
        let kept = Arc::new(iam::LocalAccessRequests::default());
        let svc = svc.with_access_requests(Arc::clone(&kept) as _);
        let maintenance = Arc::new(Turned::default());
        let svc = svc.with_maintenance(Arc::clone(&maintenance) as _);
        let id = asked(&svc).await;
        trail.down.store(true, Ordering::SeqCst);
        let refused = |s: Status| assert_eq!(s.code(), tonic::Code::Unavailable, "{s:?}");

        refused(svc.request_access(ask()).await.unwrap_err());
        refused(svc.approve_access(approve(&id)).await.unwrap_err());
        refused(svc.deny_access(deny(&id)).await.unwrap_err());
        assert_eq!(kept.count(), 1);
        let kept = svc.access_requests.get(&id).await.expect("kept");
        assert_eq!(kept.status, iam::RequestStatus::Pending);
        refused(
            svc.register_peer(alice(pb::RegisterPeerRequest {
                site_name: "site-b".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err(),
        );
        assert!(svc.federation.list_peers().is_empty());
        refused(
            svc.set_maintenance_mode(alice(pb::SetMaintenanceModeRequest {
                enabled: true,
                ..Default::default()
            }))
            .await
            .unwrap_err(),
        );
        assert_eq!(maintenance.turned(), [false; 0]);
        refused(
            svc.create_organization(alice(pb::CreateOrganizationRequest {
                name: "acme".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err(),
        );
        assert!(svc.tenants.list_orgs().is_empty());
    }
    const SECRET: &str = "the secret";

    /// Access keys as the server has them, except that nothing is random.
    #[derive(Default)]
    struct Keys {
        follows: bool,
        kept: Mutex<Vec<(OrgId, String)>>,
    }

    #[tonic::async_trait]
    impl crate::access_keys::AccessKeyRegistry for Keys {
        async fn ready(&self) -> Result<(), Status> {
            if self.follows {
                return Err(Status::failed_precondition(crate::access_keys::NOT_LEADER));
            }
            Ok(())
        }
        async fn prepare(&self, _: OrgId) -> Result<crate::access_keys::NewAccessKey, Status> {
            Ok(crate::access_keys::NewAccessKey {
                id: crate::access_keys::access_key_id([0; 18]),
                secret: SECRET.to_owned().into(),
            })
        }
        async fn record(&self, tenant: OrgId, id: &str) -> Result<u64, Status> {
            self.kept.lock().unwrap().push((tenant, id.to_owned()));
            Ok(5)
        }
        async fn list(&self, tenant: OrgId) -> Result<Vec<crate::access_keys::AccessKey>, Status> {
            let kept = self.kept.lock().unwrap();
            let own = kept.iter().filter(|(of, _)| *of == tenant);
            let own = own.map(|(_, id)| crate::access_keys::AccessKey {
                id: id.clone(),
                issued_ms: 5,
            });
            Ok(own.collect())
        }
        async fn revoke(&self, tenant: OrgId, id: &str) -> Result<(), Status> {
            let mut kept = self.kept.lock().unwrap();
            let before = kept.len();
            kept.retain(|key| *key != (tenant, id.to_owned()));
            if kept.len() == before {
                return Err(Status::not_found("the tenant has no such access key"));
            }
            Ok(())
        }
    }

    fn with_keys(keys: Keys) -> (ControlGrpc, Arc<Trail>, Arc<Keys>) {
        let (svc, trail) = fixture();
        let keys = Arc::new(keys);
        (svc.with_access_keys(Arc::clone(&keys) as _), trail, keys)
    }

    const ADMIN: &str = "tenant t admin CN=bob";

    fn admin<T>(body: T) -> Request<T> {
        by(CallerRole::Tenant(TENANT), ADMIN, body)
    }

    fn revoke(id: &str) -> pb::RevokeAccessKeyRequest {
        pb::RevokeAccessKeyRequest {
            access_key_id: id.into(),
        }
    }

    /// ADR-058 D2: the tenant's admin has the secret once, and the audit log
    /// the id only.
    #[tokio::test]
    async fn an_access_key_is_recorded_for_the_tenant_of_the_certificate() {
        let (svc, trail, _) = with_keys(Keys::default());
        let made = svc.create_access_key(admin(pb::CreateAccessKeyRequest {}));
        let made = made.await.expect("made").into_inner();
        assert_eq!(made.secret_access_key, SECRET);
        let key = made.access_key.expect("a key");
        assert_eq!(key.issued_ms, 5);
        let id = key.access_key_id.clone();
        let change = |revoke| ControlAuditAction::ChangeAccessKey {
            tenant: TENANT,
            id: id.clone(),
            revoke,
        };
        assert_eq!(trail.one(ADMIN), change(false));

        let listed = svc.list_access_keys(admin(pb::ListAccessKeysRequest {}));
        let listed = listed.await.expect("listed").into_inner();
        assert_eq!(listed.access_keys, [key]);

        // Another tenant's admin neither sees it nor can revoke it.
        let other = CallerRole::Tenant(OrgId(uuid::Uuid::nil()));
        let listed = svc.list_access_keys(by(other, "x", pb::ListAccessKeysRequest {}));
        assert_eq!(listed.await.expect("listed").into_inner().access_keys, []);
        let refused = svc.revoke_access_key(by(other, "x", revoke(&id)));
        let refused = refused.await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::NotFound);
        trail.seen.lock().unwrap().clear();

        let revoked = svc.revoke_access_key(admin(revoke(&id)));
        revoked.await.expect("revoked");
        assert_eq!(trail.one(ADMIN), change(true));
        let listed = svc.list_access_keys(admin(pb::ListAccessKeysRequest {}));
        assert_eq!(listed.await.expect("listed").into_inner().access_keys, []);
    }

    /// I-T4: a cluster admin who could make itself a key could read any
    /// tenant's data.
    #[tokio::test]
    async fn only_a_tenant_admin_has_to_do_with_access_keys() {
        let (svc, trail, keys) = with_keys(Keys::default());
        let id = crate::access_keys::access_key_id([0; 18]);
        for role in [
            CallerRole::ClusterAdmin,
            CallerRole::Sre,
            CallerRole::Unknown,
        ] {
            let refused = [
                svc.create_access_key(by(role, "x", pb::CreateAccessKeyRequest {}))
                    .await
                    .map(|_| ()),
                svc.list_access_keys(by(role, "x", pb::ListAccessKeysRequest {}))
                    .await
                    .map(|_| ()),
                svc.revoke_access_key(by(role, "x", revoke(&id)))
                    .await
                    .map(|_| ()),
            ];
            for refused in refused {
                let code = refused.unwrap_err().code();
                assert_eq!(code, tonic::Code::PermissionDenied);
            }
        }
        assert!(trail.seen.lock().unwrap().is_empty());
        assert!(keys.kept.lock().unwrap().is_empty());
    }

    /// The command goes on to the next server, so nothing may have happened
    /// at this one, an audit record included.
    #[tokio::test]
    async fn a_node_that_does_not_lead_leaves_no_trace_of_an_access_key() {
        let (svc, trail, keys) = with_keys(Keys {
            follows: true,
            ..Keys::default()
        });
        let id = crate::access_keys::access_key_id([0; 18]);
        let made = svc.create_access_key(admin(pb::CreateAccessKeyRequest {}));
        let made = made.await.map(|_| ());
        let revoked = svc.revoke_access_key(admin(revoke(&id))).await.map(|_| ());
        for refused in [made, revoked] {
            let refused = refused.unwrap_err();
            assert_eq!(refused.message(), crate::access_keys::NOT_LEADER);
        }
        assert!(trail.seen.lock().unwrap().is_empty());
        assert!(keys.kept.lock().unwrap().is_empty());
    }

    /// I-A7: what can't be recorded does not happen.
    #[tokio::test]
    async fn an_access_key_needs_its_audit_record() {
        let (svc, trail, keys) = with_keys(Keys::default());
        trail.down.store(true, Ordering::SeqCst);
        let made = svc.create_access_key(admin(pb::CreateAccessKeyRequest {}));
        assert!(made.await.is_err());
        assert!(keys.kept.lock().unwrap().is_empty());
        // Nor is one revoked without.
        let id = crate::access_keys::access_key_id([0; 18]);
        let kept = vec![(TENANT, id.clone())];
        keys.kept.lock().unwrap().clone_from(&kept);
        let revoked = svc.revoke_access_key(admin(revoke(&id)));
        assert!(revoked.await.is_err());
        assert_eq!(*keys.kept.lock().unwrap(), kept);
    }

    /// Somebody pastes the secret in the place of the id.
    #[tokio::test]
    async fn what_is_no_access_key_id_is_not_repeated() {
        let (svc, trail, _) = with_keys(Keys::default());
        let refused = svc.revoke_access_key(admin(revoke(SECRET)));
        let refused = refused.await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(!refused.message().contains(SECRET));
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    use crate::unnamed::{UnnamedObject, UnnamedObjects, MAX_LISTED};
    use kiseki_common::rights::Requester;

    const SPACE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(77));

    /// As many objects without a name as it says, of one tenant's namespace.
    #[derive(Default)]
    struct Unnamed {
        count: u128,
        done: Mutex<Vec<(CompositionId, Option<String>)>>,
    }

    /// The tenant of the requester, who has to be its admin by the certificate's name.
    fn is_the_admin(who: &Requester) -> OrgId {
        assert!(who.is_tenant_admin(), "by office");
        let identity = who.identity().expect("the certificate's");
        assert_eq!(identity.issuer, "certificate");
        assert_ne!(identity.subject, "");
        who.tenant()
    }

    impl Unnamed {
        fn change(
            &self,
            (tenant, namespace): (OrgId, NamespaceId),
            id: CompositionId,
            name: Option<String>,
        ) -> Result<(), Status> {
            if (tenant, namespace) != (TENANT, SPACE) {
                return Err(Status::not_found("no such namespace"));
            }
            self.done.lock().unwrap().push((id, name));
            Ok(())
        }
    }

    #[tonic::async_trait]
    impl UnnamedObjects for Unnamed {
        async fn list(
            &self,
            admin: &Requester,
            namespace: NamespaceId,
            after: Option<CompositionId>,
            limit: usize,
        ) -> Result<Vec<UnnamedObject>, Status> {
            assert_eq!((is_the_admin(admin), namespace), (TENANT, SPACE));
            let first = after.map_or(0, |id| id.0.as_u128()) + 1;
            let objects = (first..=self.count).map(|id| UnnamedObject {
                id: CompositionId(uuid::Uuid::from_u128(id)),
                size: 3,
                written_ms: 4,
                replaced: true,
            });
            Ok(objects.take(limit).collect())
        }
        async fn name(
            &self,
            admin: &Requester,
            namespace: NamespaceId,
            id: CompositionId,
            name: String,
        ) -> Result<(CompositionId, bool), Status> {
            self.change((is_the_admin(admin), namespace), id, Some(name))?;
            Ok((CompositionId(uuid::Uuid::from_u128(1_000_000)), false))
        }
        async fn remove(
            &self,
            admin: &Requester,
            namespace: NamespaceId,
            id: CompositionId,
        ) -> Result<Option<u64>, Status> {
            self.change((is_the_admin(admin), namespace), id, None)?;
            Ok(Some(7))
        }
    }

    fn with_unnamed(count: u128) -> (ControlGrpc, Arc<Trail>, Arc<Unnamed>) {
        let (svc, trail) = fixture();
        let objects = Arc::new(Unnamed {
            count,
            done: Mutex::default(),
        });
        let svc = svc.with_unnamed_objects(Arc::clone(&objects) as _);
        (svc, trail, objects)
    }

    fn space() -> pb::NamespaceId {
        let value = SPACE.0.to_string();
        pb::NamespaceId { value }
    }

    fn object(id: u128) -> pb::CompositionId {
        named_id(CompositionId(uuid::Uuid::from_u128(id)))
    }

    fn list_unnamed(after: u128, limit: u32) -> pb::ListUnnamedObjectsRequest {
        pb::ListUnnamedObjectsRequest {
            namespace_id: Some(space()),
            after: (after != 0).then(|| object(after)),
            limit,
        }
    }

    fn name_it(name: &str) -> pb::NameUnnamedObjectRequest {
        pb::NameUnnamedObjectRequest {
            namespace_id: Some(space()),
            object_id: Some(object(5)),
            name: name.into(),
        }
    }

    fn remove_it() -> pb::RemoveUnnamedObjectRequest {
        pb::RemoveUnnamedObjectRequest {
            namespace_id: Some(space()),
            object_id: Some(object(5)),
        }
    }

    /// The pages together are the whole list, and only the last says that it
    /// is the last.
    #[tokio::test]
    async fn objects_without_a_name_are_listed_in_pages() {
        let count = MAX_LISTED as u128 + 1;
        let (svc, trail, _) = with_unnamed(count);
        for (limit, pages) in [(0, 2), (u32::MAX, 2), (1000, 2), (500, 3)] {
            let (mut after, mut seen, mut asked) = (0, Vec::new(), 0);
            loop {
                let page = svc.list_unnamed_objects(admin(list_unnamed(after, limit)));
                let page = page.await.expect("a page").into_inner();
                asked += 1;
                assert!(page.objects.len() <= MAX_LISTED);
                let one = &page.objects[0];
                assert_eq!((one.size_bytes, one.written_ms, one.replaced), (3, 4, true));
                let ids = page.objects.into_iter().map(|o| {
                    let id = asked_object(o.object_id.as_ref()).expect("an id");
                    id.0.as_u128()
                });
                seen.extend(ids);
                if !page.more {
                    break;
                }
                after = *seen.last().expect("one");
            }
            assert_eq!(asked, pages, "limit {limit}");
            assert_eq!(seen, (1..=count).collect::<Vec<_>>());
        }
        assert!(
            trail.seen.lock().unwrap().is_empty(),
            "looking is no change"
        );
    }

    /// @lemma I-Acc10. What the admin does by office is recorded, with the
    /// object and without the name.
    #[tokio::test]
    async fn naming_or_removing_an_object_is_recorded_without_the_name() {
        let (svc, trail, objects) = with_unnamed(9);
        let change = |remove| ControlAuditAction::ChangeUnnamedObject {
            tenant: TENANT,
            namespace: SPACE,
            object: CompositionId(uuid::Uuid::from_u128(5)),
            remove,
        };
        let named = svc.name_unnamed_object(admin(name_it("a/b"))).await;
        let named = named.expect("named").into_inner();
        assert_eq!(
            (named.object_id, named.old_removed),
            (Some(object(1_000_000)), false)
        );
        assert_eq!(trail.one(ADMIN), change(false));

        let gone = svc.remove_unnamed_object(admin(remove_it())).await;
        // HIPAA keeps it, and the admin hears until when.
        assert_eq!(gone.expect("removed").into_inner().kept_until_ms, 7);
        assert_eq!(trail.one(ADMIN), change(true));
        let id = CompositionId(uuid::Uuid::from_u128(5));
        let done = std::mem::take(&mut *objects.done.lock().unwrap());
        assert_eq!(done, [(id, Some("a/b".to_owned())), (id, None)]);

        // Not recorded, not done.
        trail.down.store(true, Ordering::SeqCst);
        let named = svc.name_unnamed_object(admin(name_it("c"))).await;
        assert_eq!(named.unwrap_err().code(), tonic::Code::Unavailable);
        let gone = svc.remove_unnamed_object(admin(remove_it())).await;
        assert_eq!(gone.unwrap_err().code(), tonic::Code::Unavailable);
        assert!(objects.done.lock().unwrap().is_empty());
    }

    /// Nobody but the tenant's own admin: not the cluster's (I-T4), and not
    /// somebody of the tenant.
    #[tokio::test]
    async fn only_the_tenants_admin_sees_objects_without_a_name() {
        let (svc, trail, objects) = with_unnamed(9);
        for role in [
            CallerRole::ClusterAdmin,
            CallerRole::Sre,
            CallerRole::Unknown,
        ] {
            let listed = svc.list_unnamed_objects(by(role, "x", list_unnamed(0, 0)));
            assert_eq!(
                listed.await.unwrap_err().code(),
                tonic::Code::PermissionDenied
            );
            let named = svc.name_unnamed_object(by(role, "x", name_it("n")));
            assert_eq!(
                named.await.unwrap_err().code(),
                tonic::Code::PermissionDenied
            );
            let gone = svc.remove_unnamed_object(by(role, "x", remove_it()));
            assert_eq!(
                gone.await.unwrap_err().code(),
                tonic::Code::PermissionDenied
            );
        }
        assert!(objects.done.lock().unwrap().is_empty());
        assert!(trail.seen.lock().unwrap().is_empty());

        let nameless = svc.name_unnamed_object(admin(name_it(""))).await;
        assert_eq!(nameless.unwrap_err().code(), tonic::Code::InvalidArgument);
        assert!(trail.seen.lock().unwrap().is_empty());
    }
}
