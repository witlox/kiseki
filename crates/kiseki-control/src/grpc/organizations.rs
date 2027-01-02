//! The calls for [`crate::organizations`], and the list of a tenant's namespaces.

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::ComplianceTag;
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::access_requests::no_approval;
use super::authz::{extract_role, require_admin, require_admin_or_tenant, CallerRole};
use super::control_service::{asked_namespace, control_actor, org_id_of, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::iam::AccessRequest;
use crate::organizations::{Organization, OrganizationName, Organizations, LISTED_AT_ONCE};

const NOTHING_KEPT: &str = "a server without a control-plane group keeps no organizations; a \
                            tenant needs none, its certificate says who it is";

const NO_RECORD: &str = "no record; a tenant needs none";

const NOT_BUILT: &str = "nothing names a project or a workload yet; a bucket or the tenant stands \
                         for it (G53, G62)";

fn tags_of(numbers: &[i32]) -> Result<Vec<ComplianceTag>, Status> {
    let known = |number: &i32| match number {
        1 => Ok(ComplianceTag::Hipaa),
        2 => Ok(ComplianceTag::Gdpr),
        3 => Ok(ComplianceTag::RevFadp),
        4 => Err(Status::unimplemented(
            "nothing keeps data in one country yet, so nothing would follow that tag; nothing was \
             created",
        )),
        // Dropped, it would leave the caller believing that it applies.
        _ => Err(Status::invalid_argument(format!(
            "unknown compliance tag {number}; nothing was created"
        ))),
    };
    numbers.iter().map(known).collect()
}

/// For an answer. A cluster may have a tag from before that is not given any more; one that
/// this API has no number for is shown as 0.
fn numbers_of(tags: &[ComplianceTag]) -> Vec<i32> {
    let number = |tag: &ComplianceTag| match tag {
        ComplianceTag::Hipaa => 1,
        ComplianceTag::Gdpr => 2,
        ComplianceTag::RevFadp => 3,
        ComplianceTag::SwissResidency => 4,
        ComplianceTag::Custom(_) => 0,
    };
    tags.iter().map(number).collect()
}

fn told(organization: Organization) -> pb::Organization {
    let name = organization.name.as_ref();
    pb::Organization {
        org_id: Some(pb::OrgId {
            value: organization.tenant.0.to_string(),
        }),
        name: name.map_or_else(String::new, |name| name.shown().to_owned()),
        compliance_tags: numbers_of(&organization.tags),
    }
}

/// What is asked for, if it can be had. What nothing would follow is refused, or it would be
/// believed.
fn asked(
    ask: pb::CreateOrganizationRequest,
) -> Result<(OrganizationName, Vec<ComplianceTag>), Status> {
    let name = OrganizationName::new(ask.name);
    if let Some(why) = name.problem() {
        return Err(Status::invalid_argument(why));
    }
    let tags = tags_of(&ask.compliance_tags)?;
    let limits = |q: &pb::Quota| [q.capacity_bytes, q.iops, q.metadata_ops_per_sec];
    let quota = ask.quota.as_ref().map(limits);
    if quota
        .into_iter()
        .flatten()
        .flatten()
        .any(|limit| limit != 0)
    {
        return Err(Status::unimplemented(
            "nothing is created with a quota; a tenant's is set with SetQuota",
        ));
    }
    if ask.dedup_policy != 0 {
        return Err(Status::unimplemented(
            "a tenant has no dedup policy to choose; nothing was created",
        ));
    }
    Ok((name, tags))
}

/// Whose record or namespaces are asked for. A tenant's admin may leave it out.
fn whose<T>(request: &Request<T>, named: Option<&pb::OrgId>) -> Result<OrgId, Status> {
    if let (None, CallerRole::Tenant(own)) = (named, extract_role(request)) {
        return Ok(own);
    }
    let named = named.map_or("", |id| id.value.as_str());
    require_admin_or_tenant(request, named)?;
    org_id_of(named).ok_or_else(|| Status::invalid_argument("org_id is not a tenant's id"))
}

impl ControlGrpc {
    fn kept_organizations(&self) -> Result<Arc<dyn Organizations>, Status> {
        let kept = self.organizations.as_ref();
        kept.cloned()
            .ok_or_else(|| Status::failed_precondition(NOTHING_KEPT))
    }

    pub(super) async fn make_organization(
        &self,
        request: Request<pb::CreateOrganizationRequest>,
    ) -> Result<Response<pb::CreateOrganizationResponse>, Status> {
        require_admin(&request)?;
        let actor = control_actor(&request);
        let (name, tags) = asked(request.into_inner())?;
        let recorder = Arc::clone(self.require_audit("CreateOrganization")?);
        let kept = self.kept_organizations()?;
        kept.ready().await?;
        // Two at the same moment are told apart when the entry is applied. Here only so that a
        // plain second try leaves no record of a tenant that never was.
        if kept
            .list()
            .await?
            .iter()
            .any(|o| o.name.as_ref() == Some(&name))
        {
            return Err(Status::already_exists(
                "CreateOrganization: another organization has this name; nothing was created",
            ));
        }
        let tenant = OrgId(uuid::Uuid::new_v4());
        let action = ControlAuditAction::CreateTenancy {
            tenant,
            policy: format!("compliance tags {tags:?}"),
        };
        audited(recorder, actor, action, move || async move {
            kept.create(tenant, name, tags).await
        })
        .await?;
        Ok(Response::new(pb::CreateOrganizationResponse {
            org_id: Some(pb::OrgId {
                value: tenant.0.to_string(),
            }),
        }))
    }

    pub(super) async fn organization(
        &self,
        request: Request<pb::GetOrganizationRequest>,
    ) -> Result<Response<pb::Organization>, Status> {
        let tenant = whose(&request, request.get_ref().org_id.as_ref())?;
        let found = self.kept_organizations()?.get(tenant).await?;
        let found = found.ok_or_else(|| Status::not_found(NO_RECORD))?;
        Ok(Response::new(told(found)))
    }

    pub(super) async fn organizations(
        &self,
        request: &Request<pb::ListOrganizationsRequest>,
    ) -> Result<Response<pb::ListOrganizationsResponse>, Status> {
        require_admin(request)?;
        let all = self.kept_organizations()?.list().await?;
        Ok(Response::new(pb::ListOrganizationsResponse {
            organizations: all.into_iter().map(told).collect(),
        }))
    }

    /// `I-T4`, `I-A7`: a cluster admin sees them under an approval of its own, and only after
    /// the tenant's trail says so. What it may not see is refused before anything is looked up.
    pub(super) async fn namespaces_of(
        &self,
        request: Request<pb::ListNamespacesRequest>,
    ) -> Result<Response<pb::ListNamespacesResponse>, Status> {
        let tenant = whose(&request, request.get_ref().org_id.as_ref())?;
        let by_cluster_admin = extract_role(&request) == CallerRole::ClusterAdmin;
        let approval = if by_cluster_admin {
            let id = &request.get_ref().access_request_id;
            Some(self.approval_of(&request, id, tenant).await?)
        } else {
            None
        };
        let actor = control_actor(&request);
        let after = request.get_ref().after.as_ref();
        let after = after.map(|id| asked_namespace(Some(id))).transpose()?;
        let kept = self.kept_organizations()?;
        if let Some(approval) = &approval {
            let recorder = Arc::clone(self.require_audit("ListNamespaces")?);
            let action = ControlAuditAction::ReadNamespaces {
                tenant,
                request_id: approval.id.clone(),
            };
            // The record may have taken a while.
            let (requests, id) = (Arc::clone(&self.access_requests), approval.id.clone());
            audited(recorder, actor, action, move || async move {
                let now = requests.get(&id).await;
                let still = now.is_some_and(|a| a.can_access(&tenant.0.to_string()));
                still.then_some(()).ok_or_else(no_approval)
            })
            .await?;
        }
        let covered = |approval: &AccessRequest, id| approval.covers(Some(id));
        let mut listed = kept.namespaces(tenant, after).await?;
        // Before it is cut, or one that is approved might never be in what is left.
        listed.retain(|n| approval.as_ref().is_none_or(|a| covered(a, n.id)));
        let more = listed.len() > LISTED_AT_ONCE;
        listed.truncate(LISTED_AT_ONCE);
        let mut names = if approval.is_none() {
            kept.names(tenant).await
        } else {
            std::collections::HashMap::new()
        };
        let listed = listed.into_iter().map(|n| pb::ListedNamespace {
            name: names.remove(&n.id).unwrap_or_default(),
            namespace_id: Some(pb::NamespaceId {
                value: n.id.0.to_string(),
            }),
            shards: n.shards,
            compliance_tags: numbers_of(&n.tags),
        });
        Ok(Response::new(pb::ListNamespacesResponse {
            namespaces: listed.collect(),
            more,
        }))
    }

    /// Kept, a project or a workload would be a label that looks like a boundary. Only whoever
    /// might have made one hears that.
    pub(super) fn not_built<T>(request: &Request<T>, org: Option<&pb::OrgId>) -> Status {
        let may = require_admin_or_tenant(request, org.map_or("", |id| id.value.as_str()));
        may.err()
            .unwrap_or_else(|| Status::unimplemented(NOT_BUILT))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::sync::Mutex;

    use kiseki_common::ids::NamespaceId;
    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;

    use super::super::authz::AuthenticatedRole;
    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;
    use crate::iam::{AccessLevel, AccessRequestRegistry as _, AccessScope, LocalAccessRequests};
    use crate::organizations::Listed;

    const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(8));
    const NAME: &str = "marker-name";
    const ALICE: &str = "CN=alice";

    #[derive(Default)]
    struct Kept {
        follows: AtomicBool,
        cut_off: AtomicBool,
        made: Mutex<Vec<Organization>>,
        namespaces: u128,
    }

    #[tonic::async_trait]
    impl Organizations for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows.load(SeqCst))
                .then_some(())
                .ok_or_else(not_leader)
        }
        async fn create(
            &self,
            tenant: OrgId,
            name: OrganizationName,
            tags: Vec<ComplianceTag>,
        ) -> Result<(), Status> {
            let name = Some(name);
            let made = Organization { tenant, name, tags };
            self.made.lock().unwrap().push(made);
            Ok(())
        }
        async fn list(&self) -> Result<Vec<Organization>, Status> {
            if self.cut_off.load(SeqCst) {
                return Err(Status::unavailable("this node lags behind"));
            }
            Ok(self.made.lock().unwrap().clone())
        }
        async fn get(&self, tenant: OrgId) -> Result<Option<Organization>, Status> {
            let all = self.list().await?;
            Ok(all.into_iter().find(|o| o.tenant == tenant))
        }
        /// The tenant's first is called "trials"; `OTHER` has one too.
        async fn namespaces(
            &self,
            tenant: OrgId,
            after: Option<NamespaceId>,
        ) -> Result<Vec<Listed>, Status> {
            self.list().await?;
            let trials = NamespaceId::named("trials");
            let others = (1..self.namespaces).map(|n| NamespaceId(uuid::Uuid::from_u128(n)));
            let all: Vec<_> = if tenant == TENANT {
                others.chain([trials]).collect()
            } else {
                vec![NamespaceId(uuid::Uuid::from_u128(1 << 70))]
            };
            let all = all
                .into_iter()
                .filter(|id| after.is_none_or(|a| id.0 > a.0));
            let listed = all.map(|id| Listed {
                id,
                shards: 3,
                tags: vec![ComplianceTag::Gdpr, ComplianceTag::Custom("x".into())],
            });
            Ok(listed.collect())
        }
        async fn names(&self, tenant: OrgId) -> HashMap<NamespaceId, String> {
            assert_eq!(tenant, TENANT, "whose names");
            HashMap::from([(NamespaceId::named("trials"), "trials".to_owned())])
        }
    }

    struct There {
        svc: ControlGrpc,
        trail: Arc<Trail>,
        kept: Arc<Kept>,
        requests: Arc<LocalAccessRequests>,
    }

    fn there(namespaces: u128) -> There {
        let (svc, trail) = fixture();
        let kept = Arc::new(Kept {
            namespaces,
            ..Kept::default()
        });
        let requests = Arc::new(LocalAccessRequests::default());
        let svc = svc.with_organizations(Arc::clone(&kept) as _);
        let svc = svc.with_access_requests(Arc::clone(&requests) as _);
        There {
            svc,
            trail,
            kept,
            requests,
        }
    }

    impl There {
        fn has_a_record(self) -> Self {
            let made = Organization {
                tenant: TENANT,
                name: Some(OrganizationName::new(NAME.into())),
                tags: vec![ComplianceTag::RevFadp],
            };
            self.kept.made.lock().unwrap().push(made);
            self
        }

        fn nothing_recorded(&self) -> bool {
            self.trail.seen.lock().unwrap().is_empty()
        }

        /// That `who` asked for it, and that `of` approved.
        async fn approved(&self, id: &str, who: &str, of: OrgId, only: Option<&str>, hours: u32) {
            self.asked(id, who, of, only, hours).await;
            self.requests.answer(id, true).await.unwrap();
        }

        async fn asked(&self, id: &str, who: &str, of: OrgId, only: Option<&str>, hours: u32) {
            let scope = only.map_or(AccessScope::Tenant, |_| AccessScope::Namespace);
            let (of, only) = (of.0.to_string(), only.unwrap_or_default());
            let level = AccessLevel::ReadOnly;
            let request = AccessRequest::new(id, who, &of, scope, only, level, hours);
            self.requests.record(request).await.unwrap();
        }

        async fn alice_lists(&self, id: &str) -> Result<pb::ListNamespacesResponse, Status> {
            let ask = namespaces(Some(TENANT), id);
            let listed = self.svc.list_namespaces(alice(ask)).await;
            listed.map(Response::into_inner)
        }
    }

    fn alice<T>(body: T) -> Request<T> {
        by(CallerRole::ClusterAdmin, ALICE, body)
    }

    fn named(name: &str) -> pb::CreateOrganizationRequest {
        pb::CreateOrganizationRequest {
            name: name.to_owned(),
            ..Default::default()
        }
    }

    #[allow(clippy::unnecessary_wraps)]
    fn id(tenant: OrgId) -> Option<pb::OrgId> {
        Some(pb::OrgId {
            value: tenant.0.to_string(),
        })
    }

    fn namespaces(tenant: Option<OrgId>, request: &str) -> pb::ListNamespacesRequest {
        pb::ListNamespacesRequest {
            org_id: tenant.and_then(id),
            access_request_id: request.to_owned(),
            after: None,
        }
    }

    fn code<T>(answer: Result<T, Status>) -> Code {
        answer.map_or_else(|refused| refused.code(), |_| Code::Ok)
    }

    const NOBODY_ELSE: [CallerRole; 3] = [
        CallerRole::AuditReceiver(TENANT),
        CallerRole::Sre,
        CallerRole::Unknown,
    ];

    /// §7.6, each cell of the table.
    #[tokio::test]
    async fn each_call_has_its_callers() {
        let at = there(2).has_a_record();
        at.approved("yes", ALICE, TENANT, None, 1).await;
        let (admin, own) = (CallerRole::ClusterAdmin, CallerRole::Tenant(TENANT));
        let stranger = CallerRole::Tenant(OTHER);
        let (ok, no) = (Code::Ok, Code::PermissionDenied);
        let not_built = Code::Unimplemented;
        // Create, list, get, namespaces, project, workload.
        let mut table = vec![
            (admin, [ok, ok, ok, ok, not_built, not_built]),
            (own, [no, no, ok, ok, not_built, not_built]),
            (stranger, [no; 6]),
        ];
        table.extend(NOBODY_ELSE.map(|role| (role, [no; 6])));
        for (role, want) in table {
            let svc = &at.svc;
            let create = by(role, ALICE, named("another"));
            let list = by(role, ALICE, pb::ListOrganizationsRequest {});
            let get = by(
                role,
                ALICE,
                pb::GetOrganizationRequest { org_id: id(TENANT) },
            );
            let of = by(role, ALICE, namespaces(Some(TENANT), "yes"));
            let project = pb::CreateProjectRequest {
                org_id: id(TENANT),
                ..Default::default()
            };
            let workload = pb::CreateWorkloadRequest {
                org_id: id(TENANT),
                ..Default::default()
            };
            let got = [
                code(svc.create_organization(create).await),
                code(svc.list_organizations(list).await),
                code(svc.get_organization(get).await),
                code(svc.list_namespaces(of).await),
                code(svc.create_project(by(role, ALICE, project)).await),
                code(svc.create_workload(by(role, ALICE, workload)).await),
            ];
            assert_eq!(got, want, "{role:?}");
        }
    }

    /// `I-K9`, `I-A7`: it is made with its tags, and on record before. Whoever asks for it sees
    /// what was made. The name is in no record.
    #[tokio::test]
    async fn it_is_made_with_its_tags_and_on_record() {
        let at = there(1);
        let ask = pb::CreateOrganizationRequest {
            compliance_tags: vec![1, 2, 3],
            quota: Some(pb::Quota {
                iops: Some(0),
                ..Default::default()
            }),
            ..named(NAME)
        };
        let made = at.svc.create_organization(alice(ask)).await.expect("made");
        let made = made.into_inner().org_id.unwrap();
        let tenant = org_id_of(&made.value).unwrap();
        let trail = format!("{:?}", at.trail.seen.lock().unwrap());
        assert!(!trail.contains(NAME), "{trail}");
        let policy = "compliance tags [Hipaa, Gdpr, RevFadp]".to_owned();
        let recorded = ControlAuditAction::CreateTenancy { tenant, policy };
        assert_eq!(at.trail.one(ALICE), recorded);

        let want = pb::Organization {
            org_id: Some(made.clone()),
            name: NAME.to_owned(),
            compliance_tags: vec![1, 2, 3],
        };
        let all = at
            .svc
            .list_organizations(alice(pb::ListOrganizationsRequest {}));
        assert_eq!(
            all.await.unwrap().into_inner().organizations,
            std::slice::from_ref(&want)
        );
        let role = CallerRole::Tenant(tenant);
        let asks = |org_id| by(role, "CN=bob", pb::GetOrganizationRequest { org_id });
        for org_id in [None, Some(made)] {
            let shown = at.svc.get_organization(asks(org_id)).await.unwrap();
            assert_eq!(shown.into_inner(), want);
        }
        assert!(at.nothing_recorded(), "a read of what is the admin's own");
    }

    /// What cannot be had is refused before anything is on record, and so is a name that is taken.
    /// No refusal repeats a name.
    #[tokio::test]
    async fn what_cannot_be_made_leaves_no_record() {
        let at = there(1).has_a_record();
        let quota = Some(pb::Quota {
            iops: Some(1),
            ..Default::default()
        });
        let (invalid, not_built) = (Code::InvalidArgument, Code::Unimplemented);
        let wrong = [
            (named(" marker"), invalid),
            (named(""), invalid),
            (named(NAME), Code::AlreadyExists),
            (
                pb::CreateOrganizationRequest {
                    compliance_tags: vec![1, 9],
                    ..named("marker")
                },
                invalid,
            ),
            // Nothing would follow it.
            (
                pb::CreateOrganizationRequest {
                    compliance_tags: vec![1, 4],
                    ..named("marker")
                },
                not_built,
            ),
            (
                pb::CreateOrganizationRequest {
                    quota,
                    ..named("marker")
                },
                not_built,
            ),
            (
                pb::CreateOrganizationRequest {
                    dedup_policy: 1,
                    ..named("marker")
                },
                not_built,
            ),
        ];
        for (ask, code) in wrong {
            let refused = at.svc.create_organization(alice(ask)).await.unwrap_err();
            assert_eq!(refused.code(), code, "{refused}");
            assert!(!refused.message().contains("marker"), "{refused}");
        }
        at.kept.follows.store(true, SeqCst);
        let refused = at.svc.create_organization(alice(named("new"))).await;
        let refused = refused.unwrap_err();
        assert!(refused.message().contains(crate::access_keys::NOT_LEADER));
        at.kept.follows.store(false, SeqCst);
        assert!(at.nothing_recorded());
        assert_eq!(at.kept.made.lock().unwrap().len(), 1);

        at.trail.down.store(true, SeqCst);
        let refused = at.svc.create_organization(alice(named("new"))).await;
        assert_eq!(refused.unwrap_err().code(), Code::Unavailable);
        assert_eq!(at.kept.made.lock().unwrap().len(), 1, "without a record");
    }

    /// One node alone keeps none, and says why, whoever asks for what.
    #[tokio::test]
    async fn a_server_without_a_control_plane_refuses() {
        let (svc, trail) = fixture();
        let requests = Arc::new(LocalAccessRequests::default());
        let svc = svc.with_access_requests(requests);
        let own = CallerRole::Tenant(TENANT);
        let get = pb::GetOrganizationRequest { org_id: None };
        let refusals = [
            svc.create_organization(alice(named("a"))).await.err(),
            svc.list_organizations(alice(pb::ListOrganizationsRequest {}))
                .await
                .err(),
            svc.get_organization(by(own, "CN=bob", get)).await.err(),
            svc.list_namespaces(by(own, "CN=bob", namespaces(None, "")))
                .await
                .err(),
        ];
        for refused in refusals {
            let refused = refused.expect("refused");
            assert_eq!(refused.code(), Code::FailedPrecondition);
            assert_eq!(refused.message(), NOTHING_KEPT);
        }
        assert!(trail.seen.lock().unwrap().is_empty());
    }

    /// A tenant that nobody made is told so, and whoever cannot tell says that.
    #[tokio::test]
    async fn no_record_is_not_an_unknown_one() {
        let at = there(1);
        let get = || alice(pb::GetOrganizationRequest { org_id: id(TENANT) });
        let none = at.svc.get_organization(get()).await.unwrap_err();
        assert_eq!((none.code(), none.message()), (Code::NotFound, NO_RECORD));
        at.kept.cut_off.store(true, SeqCst);
        let late = at.svc.get_organization(get()).await.unwrap_err();
        assert_eq!(late.code(), Code::Unavailable);
        for org_id in [None, Some(pb::OrgId { value: "x".into() })] {
            let whose = alice(pb::GetOrganizationRequest { org_id });
            let whose = at.svc.get_organization(whose).await.unwrap_err();
            assert_eq!(whose.code(), Code::InvalidArgument);
        }
    }

    /// The tenant's admin sees its own namespaces with their names, and that is on no record.
    #[tokio::test]
    async fn a_tenants_admin_sees_its_namespaces() {
        let at = there(2);
        let own = CallerRole::Tenant(TENANT);
        for ask in [namespaces(None, ""), namespaces(Some(TENANT), "")] {
            let listed = at.svc.list_namespaces(by(own, "CN=bob", ask)).await;
            let listed = listed.unwrap().into_inner();
            let rows = listed.namespaces.iter();
            let names: Vec<_> = rows.map(|n| (n.name.as_str(), n.shards)).collect();
            assert_eq!(names, [("", 3), ("trials", 3)]);
            let first = &listed.namespaces[0];
            assert!(!listed.more);
            assert_eq!(first.compliance_tags, [2, 0]);
        }
        assert!(at.nothing_recorded());
    }

    /// `I-T4`, `I-A7`: a cluster admin sees them, without their names, under an approval that it
    /// asked for itself, and the tenant's trail says so.
    #[tokio::test]
    async fn a_cluster_admin_sees_them_under_its_own_approval() {
        let at = there(2);
        at.approved("all", ALICE, TENANT, None, 1).await;
        at.approved("one", ALICE, TENANT, Some("trials"), 1).await;
        let trials = NamespaceId::named("trials").0.to_string();
        for (request, rows) in [("all", 2), ("one", 1)] {
            let listed = at.alice_lists(request).await.expect(request);
            assert_eq!(listed.namespaces.len(), rows);
            assert!(listed.namespaces.iter().all(|n| n.name.is_empty()));
            let last = listed.namespaces.last().unwrap().namespace_id.as_ref();
            assert_eq!(last.unwrap().value, trials);
            let recorded = ControlAuditAction::ReadNamespaces {
                tenant: TENANT,
                request_id: request.to_owned(),
            };
            assert_eq!(at.trail.one(ALICE), recorded);
        }
        at.trail.down.store(true, SeqCst);
        let unrecorded = at.alice_lists("all").await.unwrap_err();
        assert_eq!(unrecorded.code(), Code::Unavailable);
    }

    /// And under no other: the refusal is the same for every reason, and nothing is looked up.
    #[tokio::test]
    async fn no_other_approval_does() {
        let at = there(2);
        at.asked("waits", ALICE, TENANT, None, 1).await;
        at.asked("denied", ALICE, TENANT, None, 1).await;
        at.requests.answer("denied", false).await.unwrap();
        at.approved("bobs", "CN=bob", TENANT, None, 1).await;
        at.approved("theirs", ALICE, OTHER, None, 1).await;
        // The last one: the next request would drop it.
        at.approved("over", ALICE, TENANT, None, 0).await;
        assert!(at.requests.get("over").await.is_some());
        // Whoever looked something up would hear of that.
        at.kept.cut_off.store(true, SeqCst);
        for request in ["", "none", "waits", "denied", "over", "bobs", "theirs"] {
            let refused = at.alice_lists(request).await.expect_err(request);
            assert_eq!(refused.code(), Code::PermissionDenied, "{request}");
            let other = at.alice_lists("none").await.unwrap_err();
            assert_eq!(refused.message(), other.message(), "{request}");
        }
        // Without TLS nobody can say who asks.
        let mut nobody = Request::new(namespaces(Some(TENANT), "over"));
        let role = AuthenticatedRole(CallerRole::ClusterAdmin);
        nobody.extensions_mut().insert(role);
        let refused = at.svc.list_namespaces(nobody).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied);
        assert!(at.nothing_recorded());
    }

    /// A tenant with very many gets them in parts.
    #[tokio::test]
    async fn they_come_in_parts() {
        let own = CallerRole::Tenant(TENANT);
        let just_one = there(LISTED_AT_ONCE as u128);
        let all = by(own, "CN=bob", namespaces(None, ""));
        let all = just_one.svc.list_namespaces(all).await.unwrap();
        let all = all.into_inner();
        assert_eq!((all.namespaces.len(), all.more), (LISTED_AT_ONCE, false));
        let at = there(LISTED_AT_ONCE as u128 + 1);
        let (mut seen, mut after) = (Vec::new(), None);
        for more in [true, false] {
            let mut ask = namespaces(None, "");
            ask.after = after;
            let listed = at.svc.list_namespaces(by(own, "CN=bob", ask)).await;
            let listed = listed.unwrap().into_inner();
            assert_eq!(listed.more, more);
            let ids = listed
                .namespaces
                .into_iter()
                .map(|n| n.namespace_id.unwrap());
            seen.extend(ids.map(|id| id.value));
            after = Some(pb::NamespaceId {
                value: seen.last().unwrap().clone(),
            });
        }
        assert_eq!(seen.len(), LISTED_AT_ONCE + 1);
        seen.dedup();
        assert_eq!(seen.len(), LISTED_AT_ONCE + 1);

        // "trials" is the last of them, and the only one that alice may see.
        at.approved("one", ALICE, TENANT, Some("trials"), 1).await;
        let listed = at.alice_lists("one").await.unwrap();
        assert_eq!((listed.namespaces.len(), listed.more), (1, false));
    }

    /// An approval that ends while the record is written opens nothing, and the trail says so.
    #[tokio::test]
    async fn an_approval_that_has_ended_meanwhile_opens_nothing() {
        let at = there(2);
        at.approved("ends", ALICE, TENANT, None, 1).await;
        let requests = Arc::clone(&at.requests);
        *at.trail.meanwhile.lock().unwrap() = Some(Box::new(move || requests.end("ends")));
        let refused = at.alice_lists("ends").await.expect_err("it is over");
        assert_eq!(refused.code(), Code::PermissionDenied);
    }
}
