//! A cluster admin's reads of a tenant's configuration and object records
//! (I-A7, I-T4): projects, workloads, namespaces and compositions.
//!
//! Such a read names an access request (`?access_request=<id>`) which that
//! tenant approved and whose window is open. The admin routes share one
//! token, so the token does not say which admin reads; the request does.
//! Each read is recorded in the tenant's own audit trail before it is
//! answered, and refused if it cannot be recorded (route (a)).
//!
//! `KISEKI_AUDIT_CROSS_TENANT_READ`, the development opt-in, admits a read
//! that names no request. It is recorded all the same. A read that names a
//! request is judged by that request, opted in or not.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use kiseki_audit::{audit_text, AuditText, Named, Typed};
use kiseki_common::ids::OrgId;
use kiseki_control::iam::{AccessRequest, AccessScope};
use serde_json::{json, Value};

use super::api::UiState;

/// A refusal, ready to send.
pub(super) type Refused = Box<Response>;

/// What a tenant read may name.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct AccessParams {
    /// The approved access request the read relies on.
    pub access_request: Option<String>,
    /// Under the opt-in, without a request: whose rows to list.
    pub tenant: Option<String>,
}

/// Why a read may go ahead, and whose data it reaches.
pub(super) enum Permit {
    /// A tenant approved this request.
    Approved(Box<AccessRequest>),
    /// The operator opted in; `None` if no tenant was named.
    OptIn(Option<OrgId>),
}

fn tenant_id(text: &str) -> Option<OrgId> {
    uuid::Uuid::parse_str(text).ok().map(OrgId)
}

impl Permit {
    /// Judge the caller's claim before anything is looked up, so a refusal
    /// says nothing about what exists.
    ///
    /// # Errors
    /// The refusal to send.
    pub(super) async fn judge(state: &UiState, params: &AccessParams) -> Result<Self, Refused> {
        let Some(id) = params.access_request.as_deref() else {
            if state.auth.cross_tenant_read_permitted() {
                return Ok(Self::OptIn(params.tenant.as_deref().and_then(tenant_id)));
            }
            return Err(Box::new(refusal(
                "a cluster admin reads a tenant's data only with that tenant's approval",
            )));
        };
        let request = match state.access_requests.as_ref() {
            Some(registry) => registry.get(id).await,
            None => None,
        };
        match request {
            Some(r) if r.grant_window_open() => Ok(Self::Approved(Box::new(r))),
            _ => Err(Box::new(refusal(
                "this node knows no approved, unexpired access request with that id",
            ))),
        }
    }

    /// Whether the permit reaches data of tenant `org`. `namespace` is the id
    /// of the namespace the data is in, or `None` for a tenant's own
    /// configuration, which an approval for one namespace does not reach.
    pub(super) fn reaches(&self, org: &str, namespace: Option<&str>) -> bool {
        let Some(owner) = tenant_id(org) else {
            return false;
        };
        match self {
            Self::Approved(r) => {
                // An approval names a namespace by its id or by its bucket,
                // which the id is derived from.
                let in_scope = r.scope == AccessScope::Tenant
                    || namespace.is_some_and(|n| {
                        let dns = &uuid::Uuid::NAMESPACE_DNS;
                        let named = uuid::Uuid::new_v5(dns, r.scope_target.as_bytes());
                        r.covers_namespace(n) || named.to_string() == n
                    });
                in_scope && r.can_access(&owner.0.to_string())
            }
            Self::OptIn(tenant) => tenant.is_none_or(|t| t == owner),
        }
    }

    fn one_namespace_only(&self) -> bool {
        matches!(self, Self::Approved(r) if r.scope == AccessScope::Namespace)
    }

    /// The one tenant whose rows a list shows.
    fn lists(&self) -> Result<OrgId, Refused> {
        match self {
            Self::Approved(r) => tenant_id(&r.tenant_id),
            Self::OptIn(tenant) => *tenant,
        }
        .ok_or_else(|| {
            let ask = json!({"error": "name the tenant to list: ?tenant=<org id>"});
            Box::new((StatusCode::BAD_REQUEST, axum::Json(ask)).into_response())
        })
    }

    /// Commit the record of this read to `tenant`'s trail.
    ///
    /// # Errors
    /// The refusal to send: what cannot be recorded is not read.
    pub(super) async fn record(
        &self,
        state: &UiState,
        tenant: OrgId,
        what: AuditText,
    ) -> Result<(), Refused> {
        let basis = match self {
            Self::Approved(r) => {
                audit_text![
                    "access request ",
                    Named(&r.id),
                    " by ",
                    Typed(&r.requester_id),
                    ", approved by the tenant"
                ]
            }
            Self::OptIn(_) => "permitted by KISEKI_AUDIT_CROSS_TENANT_READ".into(),
        };
        let recorded = append_read_record(
            state,
            tenant,
            audit_text!["cluster-admin read ", what, " (", basis, ")"],
        )
        .await;
        recorded.map_err(|why| {
            let error = format!("audit log: {why}; the read could not be recorded");
            let answer = (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({ "error": error })),
            );
            Box::new(answer.into_response())
        })
    }
}

/// Commit a cluster admin's read to the trail of the tenant whose data it
/// is: the party with an interest in knowing.
///
/// # Errors
/// Why it is not committed.
pub(super) async fn append_read_record(
    state: &UiState,
    tenant: OrgId,
    description: AuditText,
) -> Result<(), String> {
    use kiseki_audit::event::{AuditEvent, AuditEventType};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

    let audit = std::sync::Arc::clone(state.audit.as_ref().ok_or("none is wired")?);
    let now_ms = kiseki_control::iam::wall_clock_ms();
    let event = AuditEvent {
        sequence: kiseki_common::ids::SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: now_ms,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(state.node_info.node_id),
            },
            wall: WallTime {
                millis_since_epoch: now_ms,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type: AuditEventType::AdminAction,
        tenant_id: Some(tenant),
        actor: "cluster-admin".into(),
        description,
        origin_node: None,
    };
    // One at a time on a node, so a flood of reads cannot take the audit
    // log's window from holds and approvals. In a task of its own, so a
    // caller that leaves does not free the place early.
    let place = kiseki_control::control_audit::place("cluster-admin reads")
        .await
        .map_err(|s| s.message().to_owned())?;
    let committed = tokio::spawn(async move {
        let _place = place;
        audit.append_committed(event).await
    });
    committed
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn refusal(why: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({
            "error": why,
            "detail": "ask with ControlService.RequestAccess, have the tenant's admin \
                       approve it, and pass ?access_request=<id> (I-T4, I-A7)",
        })),
    )
        .into_response()
}

/// `{key: rows, "available": bool}`, with the permitted tenant's rows only.
/// `rows` gives each row's owner, its namespace's id if it is one, and the row.
async fn list(
    state: &UiState,
    params: &AccessParams,
    key: &'static str,
    rows: impl FnOnce() -> Option<Vec<(String, Option<String>, Value)>>,
) -> Result<Response, Refused> {
    let permit = Permit::judge(state, params).await?;
    let tenant = permit.lists()?;
    if key != "namespaces" && permit.one_namespace_only() {
        return Err(Box::new(refusal(
            "the approval covers one namespace, not this list",
        )));
    }
    // Looked up only now, so a refusal's timing says nothing either.
    let Some(rows) = rows() else {
        return Ok(axum::Json(json!({key: [], "available": false})).into_response());
    };
    let rows: Vec<Value> = rows
        .into_iter()
        .filter(|(org, namespace, _)| permit.reaches(org, namespace.as_deref()))
        .map(|(_, _, row)| row)
        .collect();
    permit
        .record(state, tenant, audit_text!["the ", key, " list"])
        .await?;
    Ok(axum::Json(json!({key: rows, "available": true})).into_response())
}

fn answer(r: Result<Response, Refused>) -> Response {
    r.unwrap_or_else(|refused| *refused)
}

/// `GET /admin/tenants/projects`.
pub(super) async fn api_list_projects(
    State(state): State<UiState>,
    Query(params): Query<AccessParams>,
) -> Response {
    let rows = || {
        let store = state.tenants.as_ref()?;
        let row = |p: kiseki_control::tenant::Project| {
            let row = json!({
                "id": p.id,
                "org_id": p.org_id,
                "name": p.name,
                "capacity_bytes": p.quota.capacity_bytes,
            });
            (p.org_id, None, row)
        };
        Some(store.list_projects().into_iter().map(row).collect())
    };
    answer(list(&state, &params, "projects", rows).await)
}

/// `GET /admin/tenants/workloads`.
pub(super) async fn api_list_workloads(
    State(state): State<UiState>,
    Query(params): Query<AccessParams>,
) -> Response {
    let rows = || {
        let store = state.tenants.as_ref()?;
        let row = |w: kiseki_control::tenant::Workload| {
            let row = json!({
                "id": w.id,
                "org_id": w.org_id,
                "project_id": w.project_id,
                "name": w.name,
            });
            (w.org_id, None, row)
        };
        Some(store.list_workloads().into_iter().map(row).collect())
    };
    answer(list(&state, &params, "workloads", rows).await)
}

/// `GET /admin/tenants/namespaces`.
pub(super) async fn api_list_namespaces(
    State(state): State<UiState>,
    Query(params): Query<AccessParams>,
) -> Response {
    let rows = || {
        let store = state.namespaces.as_ref()?;
        let row = |n: kiseki_control::namespace::Namespace| {
            let row = json!({
                "id": n.id,
                "org_id": n.org_id,
                "project_id": n.project_id,
                "shard_id": n.shard_id,
                "read_only": n.read_only,
            });
            (n.org_id, Some(n.id), row)
        };
        Some(store.list().into_iter().map(row).collect())
    };
    answer(list(&state, &params, "namespaces", rows).await)
}

#[derive(serde::Deserialize)]
pub(super) struct DescribeParams {
    id: String,
    access_request: Option<String>,
}

/// `GET /admin/tenants/describe?id=<id>`: an organization, project, workload
/// or namespace, whichever has the id. An organization's record is the
/// cluster admin's own; the others are the tenant's.
pub(super) async fn api_tenant_describe(
    State(state): State<UiState>,
    Query(params): Query<DescribeParams>,
) -> Response {
    answer(describe(&state, params).await)
}

async fn describe(state: &UiState, params: DescribeParams) -> Result<Response, Refused> {
    let Some(store) = state.tenants.as_ref() else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error": "tenant store not wired"})),
        )
            .into_response());
    };
    let id = params.id;
    if let Ok(o) = store.get_org(&id) {
        return Ok(axum::Json(json!({
            "kind": "organization",
            "id": o.id,
            "name": o.name,
            "quota": {
                "capacity_bytes": o.quota.capacity_bytes,
                "iops": o.quota.iops,
                "metadata_ops_per_sec": o.quota.metadata_ops_per_sec,
            },
            "compression_enabled": o.compression_enabled,
        }))
        .into_response());
    }
    let access = AccessParams {
        access_request: params.access_request,
        tenant: None,
    };
    let permit = Permit::judge(state, &access).await?;
    let found = if let Ok(p) = store.get_project(&id) {
        let row = json!({"kind": "project", "id": p.id, "org_id": p.org_id, "name": p.name});
        Some(("project", p.org_id, None, row))
    } else if let Ok(w) = store.get_workload(&id) {
        let row = json!({
            "kind": "workload",
            "id": w.id,
            "org_id": w.org_id,
            "project_id": w.project_id,
            "name": w.name,
        });
        Some(("workload", w.org_id, None, row))
    } else {
        let ns = state.namespaces.as_ref().and_then(|s| s.get(&id).ok());
        ns.map(|n| {
            let row = json!({
                "kind": "namespace",
                "id": n.id,
                "org_id": n.org_id,
                "project_id": n.project_id,
                "shard_id": n.shard_id,
                "read_only": n.read_only,
            });
            ("namespace", n.org_id, Some(n.id), row)
        })
    };
    // Another tenant's object is answered as a missing one (I-T1).
    let reached = found.filter(|(_, org, namespace, _)| permit.reaches(org, namespace.as_deref()));
    let Some((kind, org, _, row)) = reached else {
        return Ok((
            StatusCode::NOT_FOUND,
            axum::Json(json!({
                "error": format!("no org / project / workload / namespace with id {id}"),
            })),
        )
            .into_response());
    };
    let owner = tenant_id(&org).ok_or_else(|| Box::new(refusal("the object names no tenant")))?;
    permit
        .record(state, owner, audit_text![kind, " ", Typed(&id)])
        .await?;
    Ok(axum::Json(row).into_response())
}

/// Through the real router, so the gate is checked where it ships.
#[cfg(test)]
mod tests {
    use super::super::api::{ui_router, NodeInfo};
    use super::super::auth::AuthConfig;
    use super::*;
    use axum::body::Body;
    use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
    use kiseki_audit::{error::AuditError, AuditEvent};
    use kiseki_control::iam::{AccessLevel, AccessRequestRegistry, LocalAccessRequests};
    use kiseki_control::tenant::{Organization, Project, TenantStore, Workload};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tower::ServiceExt as _;

    const T: OrgId = OrgId(uuid::Uuid::from_u128(7));
    const U: OrgId = OrgId(uuid::Uuid::from_u128(8));

    /// An audit log that can be told to commit nothing.
    #[derive(Default)]
    struct Trail {
        log: AuditLog,
        down: AtomicBool,
    }

    impl AuditOps for Trail {
        fn append(&self, e: AuditEvent) {
            self.log.append(e);
        }
        fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
            self.log.query(q)
        }
        fn tip(&self, t: Option<OrgId>) -> kiseki_common::ids::SequenceNumber {
            self.log.tip(t)
        }
        fn total_events(&self) -> usize {
            self.log.total_events()
        }
        fn tenant_export(&self, t: OrgId) -> Vec<AuditEvent> {
            self.log.tenant_export(t)
        }
        fn append_committed<'a>(
            &'a self,
            event: AuditEvent,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AuditError>> + Send + 'a>>
        {
            let r = if self.down.load(Ordering::SeqCst) {
                Err(AuditError::Unavailable)
            } else {
                self.log.append(event);
                Ok(())
            };
            Box::pin(std::future::ready(r))
        }
    }

    struct Fixture {
        state: UiState,
        trail: Arc<Trail>,
        requests: Arc<LocalAccessRequests>,
        object: String,
        /// How many of T's records `recorded` has returned.
        seen: AtomicUsize,
    }

    /// Tenants T and U with a project, a workload and a namespace each, and
    /// one object, T's, in namespace "ns-7".
    #[allow(clippy::too_many_lines)] // two tenants' worth of literals
    fn fixture(opted_in: bool) -> Fixture {
        let tenants = TenantStore::new();
        let namespaces = kiseki_control::namespace::NamespaceStore::new();
        let quota = kiseki_common::tenancy::Quota {
            capacity_bytes: 0,
            iops: 0,
            metadata_ops_per_sec: 0,
        };
        for (org, n) in [(T, 7), (U, 8)] {
            let org_id = org.0.to_string();
            tenants
                .create_org(Organization {
                    id: org_id.clone(),
                    name: format!("org-{n}"),
                    compliance_tags: vec![],
                    dedup_policy: kiseki_common::tenancy::DedupPolicy::TenantIsolated,
                    quota,
                    compression_enabled: false,
                })
                .unwrap();
            tenants
                .create_project(Project {
                    id: format!("project-{n}"),
                    org_id: org_id.clone(),
                    name: format!("secret-{n}"),
                    compliance_tags: vec![],
                    quota,
                })
                .unwrap();
            tenants
                .create_workload(Workload {
                    id: format!("workload-{n}"),
                    org_id: org_id.clone(),
                    project_id: format!("project-{n}"),
                    name: format!("secret-{n}"),
                    quota,
                })
                .unwrap();
            for ns in [format!("ns-{n}"), format!("other-{n}")] {
                namespaces
                    .create(kiseki_control::namespace::Namespace {
                        id: ns,
                        org_id: org_id.clone(),
                        project_id: format!("project-{n}"),
                        shard_id: String::new(),
                        compliance_tags: vec![],
                        read_only: false,
                    })
                    .unwrap();
            }
        }
        let bucket = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"ns-7");
        let ns = kiseki_common::ids::NamespaceId(bucket);
        let compositions = kiseki_composition::composition::CompositionStore::default();
        compositions.add_namespace(kiseki_composition::Namespace {
            id: ns,
            tenant_id: T,
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        let object = compositions.create_volatile(ns, vec![], 1).unwrap();
        let trail = Arc::new(Trail::default());
        let requests = Arc::new(LocalAccessRequests::default());
        let state = UiState {
            aggregator: Arc::new(super::super::aggregator::MetricsAggregator::new(
                "127.0.0.1:9090".to_owned(),
                10,
            )),
            metrics_encode: Arc::new(String::new),
            diagnostics: super::super::events::new_shared(),
            log_store: None,
            node_info: NodeInfo {
                node_id: 1,
                s3_addr: String::new(),
                nfs_addr: String::new(),
                metrics_addr: String::new(),
                raft_peers: vec![],
            },
            compositions: Some(Arc::new(compositions)),
            local_chunk_store: None,
            small_objects: None,
            cluster_control: None,
            cluster_control_store: None,
            rights: None,
            audit: Some(Arc::clone(&trail) as _),
            master_keys: kiseki_gateway::master_keys::MasterKeySlot::default(),
            key_status: Arc::default(),
            tenants: Some(Arc::new(tenants)),
            namespaces: Some(Arc::new(namespaces)),
            access_requests: Some(Arc::clone(&requests) as _),
            drain: None,
            auth: AuthConfig {
                audit_cross_tenant_read: opted_in,
                ..AuthConfig::default()
            },
        };
        Fixture {
            state,
            trail,
            requests,
            object: object.0.to_string(),
            seen: AtomicUsize::new(0),
        }
    }

    impl Fixture {
        async fn ask(&self, id: &str, org: OrgId, namespace: Option<&str>, hours: u32) {
            let scope = namespace.map_or(AccessScope::Tenant, |_| AccessScope::Namespace);
            let request = AccessRequest::new(
                id,
                "CN=alice",
                &org.0.to_string(),
                scope,
                namespace.unwrap_or_default(),
                AccessLevel::ReadOnly,
                hours,
            );
            self.requests.record(request).await.unwrap();
        }

        async fn approved(&self, id: &str, org: OrgId, namespace: Option<&str>) {
            self.ask(id, org, namespace, 1).await;
            self.requests.answer(id, true).await.unwrap();
        }

        async fn get(&self, uri: &str) -> (StatusCode, Value) {
            let open = AuthConfig {
                admin_auth_disabled: true,
                ..AuthConfig::default()
            };
            let req = axum::http::Request::get(uri).body(Body::empty()).unwrap();
            let resp = ui_router(self.state.clone(), open)
                .oneshot(req)
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = serde_json::from_slice(&body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
            (status, body)
        }

        /// What T's trail gained since the last call, and that no other trail
        /// holds anything.
        fn recorded(&self) -> Vec<String> {
            let of = |t| -> Vec<String> {
                let all = self.trail.log.tenant_export(t);
                all.into_iter()
                    .map(|e| e.description.into_string())
                    .collect()
            };
            let t = of(T);
            assert_eq!(self.trail.log.total_events(), t.len(), "in another trail");
            let seen = self.seen.swap(t.len(), Ordering::SeqCst);
            t[seen..].to_vec()
        }

        /// Every read of T's data, with what it is recorded as.
        fn reads(&self) -> [(String, String); 7] {
            let object = &self.object;
            [
                ("/admin/tenants/projects", "the projects list"),
                ("/admin/tenants/workloads", "the workloads list"),
                ("/admin/tenants/namespaces", "the namespaces list"),
                (
                    "/admin/tenants/describe?id=project-7",
                    "project \"project-7\"",
                ),
                (
                    "/admin/tenants/describe?id=workload-7",
                    "workload \"workload-7\"",
                ),
                ("/admin/tenants/describe?id=ns-7", "namespace \"ns-7\""),
                (
                    &format!("/admin/composition/{object}"),
                    &format!("the record of object {object}"),
                ),
            ]
            .map(|(uri, what)| (uri.to_owned(), what.to_owned()))
        }
    }

    fn with(uri: &str, param: &str) -> String {
        format!("{uri}{}{param}", if uri.contains('?') { '&' } else { '?' })
    }

    #[tokio::test]
    async fn a_tenants_data_is_read_only_under_its_approval_and_recorded() {
        let f = fixture(false);
        f.approved("yes", T, None).await;
        f.ask("pending", T, None, 1).await;
        f.ask("denied", T, None, 1).await;
        f.requests.answer("denied", false).await.unwrap();
        f.ask("closed", T, None, 0).await;
        f.requests.answer("closed", true).await.unwrap();

        for (uri, what) in f.reads() {
            let (status, body) = f.get(&uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: no approval named");
            assert!(!body.to_string().contains("secret-7"), "{body}");
            for id in ["pending", "denied", "closed", "unknown"] {
                let uri = with(&uri, &format!("access_request={id}"));
                let (status, _) = f.get(&uri).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            }
            assert!(f.recorded().is_empty(), "a refused read was recorded");

            let (status, body) = f.get(&with(&uri, "access_request=yes")).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            let text = body.to_string();
            assert!(text.contains("-7\"") || text.contains(&f.object), "{body}");
            assert!(
                !body.to_string().contains("-8\""),
                "another tenant's: {body}"
            );
            assert_eq!(
                f.recorded(),
                [format!(
                    "cluster-admin read {what} (access request yes by \"CN=alice\", \
                     approved by the tenant)"
                )]
            );
        }
    }

    /// Another tenant's approval finds nothing of T's: its objects are
    /// answered exactly as missing ones, and nothing is recorded for T.
    #[tokio::test]
    async fn another_tenants_approval_reaches_nothing() {
        let f = fixture(false);
        f.approved("u", U, None).await;
        for (uri, _) in &f.reads()[3..] {
            let missing = uri
                .replace("-7", "-9")
                .replace(&f.object, &uuid::Uuid::from_u128(99).to_string());
            let (status, theirs) = f.get(&with(uri, "access_request=u")).await;
            let (gone, nothing) = f.get(&with(&missing, "access_request=u")).await;
            assert_eq!(
                (status, gone),
                (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
            );
            let same = theirs
                .to_string()
                .replace("-7", "-9")
                .replace(&f.object, &uuid::Uuid::from_u128(99).to_string());
            assert_eq!(same, nothing.to_string());
        }
        assert_eq!(f.trail.log.total_events(), 0);
        let (_, body) = f.get("/admin/tenants/projects?access_request=u").await;
        let body = body.to_string();
        assert!(body.contains("secret-8") && !body.contains("secret-7"));
    }

    /// An approval for one namespace reaches that namespace and its objects,
    /// not the tenant's other namespaces or its projects and workloads.
    #[tokio::test]
    async fn a_namespace_approval_reaches_only_that_namespace() {
        let f = fixture(false);
        f.approved("ns", T, Some("ns-7")).await;
        f.approved("other", T, Some("other-7")).await;
        let status = |uri: String| {
            let f = &f;
            async move { f.get(&uri).await.0 }
        };
        let (_, body) = f.get("/admin/tenants/namespaces?access_request=ns").await;
        let ids: Vec<&Value> = body["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| &n["id"])
            .collect();
        assert_eq!(ids, ["ns-7"]);
        let object = format!("/admin/composition/{}", f.object);
        let ok = StatusCode::OK;
        let none = StatusCode::NOT_FOUND;
        for (uri, id, want) in [
            (object.as_str(), "ns", ok),
            (object.as_str(), "other", none),
            ("/admin/tenants/describe?id=ns-7", "ns", ok),
            ("/admin/tenants/describe?id=other-7", "ns", none),
            ("/admin/tenants/describe?id=project-7", "ns", none),
            ("/admin/tenants/projects", "ns", StatusCode::FORBIDDEN),
            ("/admin/tenants/workloads", "ns", StatusCode::FORBIDDEN),
        ] {
            let uri = with(uri, &format!("access_request={id}"));
            assert_eq!(status(uri.clone()).await, want, "{uri}");
        }
    }

    /// Route (a): what the audit log cannot record is not read.
    #[tokio::test]
    async fn a_read_the_audit_log_cannot_record_is_refused() {
        for opted_in in [false, true] {
            let mut f = fixture(opted_in);
            f.approved("yes", T, None).await;
            f.trail.down.store(true, Ordering::SeqCst);
            let mut uris: Vec<String> = f
                .reads()
                .iter()
                .map(|(uri, _)| with(uri, "access_request=yes"))
                .collect();
            if opted_in {
                uris.push(with("/admin/tenants/projects", &format!("tenant={}", T.0)));
            }
            for no_log in [false, true] {
                if no_log {
                    f.state.audit = None;
                }
                for uri in &uris {
                    let (status, body) = f.get(uri).await;
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
                    assert!(!body.to_string().contains("secret-7"), "{body}");
                }
            }
        }
    }

    /// The development opt-in needs no request, but the read is recorded and
    /// a list names its tenant. A request that is named decides.
    #[tokio::test]
    async fn the_opt_in_admits_a_recorded_read_without_a_request() {
        let f = fixture(true);
        f.ask("pending", T, None, 1).await;
        for (uri, what) in f.reads() {
            let named = with(&uri, "access_request=pending");
            assert_eq!(f.get(&named).await.0, StatusCode::FORBIDDEN, "{named}");
            let (status, body) = f.get(&with(&uri, &format!("tenant={}", T.0))).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert!(
                !body.to_string().contains("-8\""),
                "another tenant's: {body}"
            );
            assert_eq!(
                f.recorded(),
                [format!(
                    "cluster-admin read {what} (permitted by KISEKI_AUDIT_CROSS_TENANT_READ)"
                )]
            );
        }
        let (status, _) = f.get("/admin/tenants/projects").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "whose projects?");
    }

    /// The opted-in read of a tenant's trail is recorded whatever flags the
    /// caller sets: any holder of the token can set `no_fanout`.
    #[tokio::test]
    async fn an_opted_in_audit_read_is_recorded_whatever_its_flags() {
        let f = fixture(true);
        for flags in ["", "&no_fanout=true", "&local_only=true&no_fanout=true"] {
            let uri = format!("/admin/audit/query?tenant={}{flags}", T.0);
            let (status, body) = f.get(&uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(f.recorded().len(), 1, "{uri}");
        }
        f.trail.down.store(true, Ordering::SeqCst);
        let uri = format!("/admin/audit/query?tenant={}&no_fanout=true", T.0);
        assert_eq!(f.get(&uri).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// An organization's record is the cluster admin's own (analyst ruling,
    /// 2026-12-22). The dashboard's fragment, polled and unapproved, shows
    /// nothing more than that.
    #[tokio::test]
    async fn organizations_stay_open_and_the_dashboard_shows_nothing_else() {
        let f = fixture(false);
        let (status, body) = f.get(&format!("/admin/tenants/describe?id={}", T.0)).await;
        assert_eq!((status, &body["name"]), (StatusCode::OK, &json!("org-7")));
        let (status, html) = f.get("/ui/fragment/tenants-table").await;
        assert_eq!(status, StatusCode::OK);
        let html = html.to_string();
        assert!(
            html.contains("org-7") && !html.contains("secret-"),
            "{html}"
        );
        assert_eq!(f.trail.log.total_events(), 0);
    }
}
