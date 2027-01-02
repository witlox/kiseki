//! A cluster admin's reads of a tenant's object records and of its audit trail
//! (I-A7, I-T4).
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

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use kiseki_audit::{audit_text, AuditText, Named, Typed};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::iam::AccessRequest;
use serde_json::json;

use super::api::UiState;

/// A refusal, ready to send.
pub(super) type Refused = Box<Response>;

/// What a tenant read may name.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct AccessParams {
    /// The approved access request the read relies on.
    pub access_request: Option<String>,
    /// Under the opt-in, without a request: whose data is meant.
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

    /// Whether the permit reaches what `tenant` has in `namespace`.
    pub(super) fn reaches(&self, tenant: OrgId, namespace: NamespaceId) -> bool {
        match self {
            Self::Approved(request) => request.reaches(tenant, Some(namespace)),
            Self::OptIn(only) => only.is_none_or(|only| only == tenant),
        }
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
            "detail": "ask with `kiseki-admin access request`, have the tenant's admin \
                       approve it, and pass ?access_request=<id> (I-T4, I-A7)",
        })),
    )
        .into_response()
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
    use kiseki_control::iam::{
        AccessLevel, AccessRequestRegistry, AccessScope, LocalAccessRequests,
    };
    use serde_json::Value;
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
        /// T's, in its bucket "ns-7".
        object: String,
        /// How many of T's records `recorded` has returned.
        seen: AtomicUsize,
    }

    fn fixture(opted_in: bool) -> Fixture {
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

        fn read(&self, param: &str) -> String {
            format!("/admin/composition/{}?{param}", self.object)
        }

        /// What a read of it is recorded as, on this basis.
        fn of_a_read(&self, basis: &str) -> [String; 1] {
            let object = &self.object;
            [format!(
                "cluster-admin read the record of object {object} ({basis})"
            )]
        }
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

        let (status, _) = f.get(&f.read("")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "no approval named");
        for id in ["pending", "denied", "closed", "unknown"] {
            let (status, _) = f.get(&f.read(&format!("access_request={id}"))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{id}");
        }
        assert!(f.recorded().is_empty(), "a refused read was recorded");

        let (status, body) = f.get(&f.read("access_request=yes")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains(&f.object), "{body}");
        let basis = "access request yes by \"CN=alice\", approved by the tenant";
        assert_eq!(f.recorded(), f.of_a_read(basis));
    }

    /// Another tenant's approval finds nothing of T's: its objects are
    /// answered exactly as missing ones, and nothing is recorded for T.
    #[tokio::test]
    async fn another_tenants_approval_reaches_nothing() {
        let f = fixture(false);
        f.approved("u", U, None).await;
        let missing = uuid::Uuid::from_u128(99).to_string();
        let theirs = f.read("access_request=u");
        let (status, theirs) = f.get(&theirs).await;
        let nothing = f.read("access_request=u").replace(&f.object, &missing);
        let (gone, nothing) = f.get(&nothing).await;
        let none = StatusCode::NOT_FOUND;
        assert_eq!((status, gone), (none, none));
        let same = theirs.to_string().replace(&f.object, &missing);
        assert_eq!(same, nothing.to_string());
        assert_eq!(f.trail.log.total_events(), 0);
    }

    /// An approval for one namespace, by its bucket or its id, reaches the objects in it and
    /// not those in another one.
    #[tokio::test]
    async fn a_namespace_approval_reaches_only_that_namespace() {
        let f = fixture(false);
        let id = NamespaceId::named("ns-7").0.to_string();
        for (request, only, want) in [
            ("bucket", "ns-7", StatusCode::OK),
            ("id", &id, StatusCode::OK),
            ("other", "other-7", StatusCode::NOT_FOUND),
        ] {
            f.approved(request, T, Some(only)).await;
            let uri = f.read(&format!("access_request={request}"));
            assert_eq!(f.get(&uri).await.0, want, "{request}");
        }
    }

    /// Route (a): what the audit log cannot record is not read.
    #[tokio::test]
    async fn a_read_the_audit_log_cannot_record_is_refused() {
        for opted_in in [false, true] {
            let mut f = fixture(opted_in);
            f.approved("yes", T, None).await;
            f.trail.down.store(true, Ordering::SeqCst);
            let mut uris = vec![f.read("access_request=yes")];
            uris.extend(opted_in.then(|| f.read(&format!("tenant={}", T.0))));
            for no_log in [false, true] {
                if no_log {
                    f.state.audit = None;
                }
                for uri in &uris {
                    let (status, body) = f.get(uri).await;
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
                    assert!(body.get("chunks").is_none(), "{body}");
                }
            }
        }
    }

    /// The development opt-in needs no request, but the read is recorded. A
    /// request that is named decides, and so does a tenant that is.
    #[tokio::test]
    async fn the_opt_in_admits_a_recorded_read_without_a_request() {
        let f = fixture(true);
        f.ask("pending", T, None, 1).await;
        let (status, _) = f.get(&f.read("access_request=pending")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = f.get(&f.read(&format!("tenant={}", U.0))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(f.recorded(), [] as [String; 0]);
        for param in [String::new(), format!("tenant={}", T.0)] {
            let (status, body) = f.get(&f.read(&param)).await;
            assert_eq!(status, StatusCode::OK, "{param}: {body}");
            let basis = "permitted by KISEKI_AUDIT_CROSS_TENANT_READ";
            assert_eq!(f.recorded(), f.of_a_read(basis));
        }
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

    /// The dashboard's fragment is polled and names no approval. It shows what a cluster admin
    /// calls the tenants and with which tags they began, and nothing that a tenant made. What
    /// somebody typed is text there, and no part of the page.
    #[tokio::test]
    async fn the_dashboard_shows_the_organizations_and_nothing_else() {
        use crate::cluster_control::commands::ControlCommand;
        use crate::cluster_control::{ControlStateMachine, NamespaceFidelity};
        use kiseki_composition::namespace::ComplianceTag;
        use kiseki_control::organizations::OrganizationName;
        let mut f = fixture(false);
        let uri = "/ui/fragment/tenants-table";
        let (_, alone) = f.get(uri).await;
        assert!(alone.to_string().contains("no control plane"), "{alone}");
        let control = ControlStateMachine::new();
        for cmd in [
            ControlCommand::CreateOrganization {
                tenant_id: T,
                name: OrganizationName::new("<b>org-7".into()),
                tags: vec![ComplianceTag::Hipaa],
            },
            ControlCommand::RecordTenantTags {
                tenant_id: U,
                tags: vec![ComplianceTag::Gdpr],
            },
            ControlCommand::CreateNamespace {
                namespace_id: "secret-7".into(),
                tenant_id: T,
                shards: Vec::new(),
                fidelity: NamespaceFidelity::default(),
            },
        ] {
            control.apply_for_tests(&cmd).await;
        }
        f.state.cluster_control = Some(Arc::new(control));
        let (status, html) = f.get(uri).await;
        assert_eq!(status, StatusCode::OK);
        let html = html.to_string();
        let (t, u) = (T.0.to_string(), U.0.to_string());
        for told in [
            &t,
            &u,
            "&lt;b&gt;org-7",
            "Hipaa",
            "Gdpr",
            "as this node has it",
        ] {
            assert!(html.contains(told), "{told}: {html}");
        }
        assert!(
            !html.contains("<b>") && !html.contains("secret-7"),
            "{html}"
        );
        let namespace = NamespaceId::named("secret-7").0.to_string();
        assert!(!html.contains(&namespace), "{html}");
        assert_eq!(f.trail.log.total_events(), 0);
    }
}
