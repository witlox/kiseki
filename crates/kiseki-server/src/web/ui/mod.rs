//! The web page for operators (ADR-025 W7). It shows, and changes nothing.
//!
//! On a cluster with TLS it has a listener of its own ([`listener`]), and a certificate says who
//! looks. Without TLS it is on the metrics port, under the rules of [`super::auth`].
//!
//! [`PANELS`] says what each panel reads. Each call goes to the handler in this process, in the
//! name of whoever looks, and through the same check as at the gRPC port.

mod commands;
mod html;
pub(crate) mod listener;
mod panels;
#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::extract::{Extension, Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use kiseki_control::grpc::authz::{AuthenticatedIdentity, AuthenticatedRole, CallerRole};
use kiseki_control::grpc::ControlGrpc;
use kiseki_transport::roles::AdminRole;
use tokio::net::TcpListener;
use tonic::Status;

use self::html::Html;
use self::listener::Caller;
use super::api::UiState;
use crate::storage_admin::{authorize, role_may_call, AdminIdentity, StorageAdminGrpc};

/// What the browser may do with an answer. Everything comes from this server, and no script or
/// style is inside a page.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                      connect-src 'self'; base-uri 'none'; form-action 'none'; \
                      frame-ancestors 'none'";

/// A call that a panel makes, by its name in the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rpc {
    /// Of `StorageAdminService`.
    Storage(&'static str),
    /// Of `ControlService`.
    Control(&'static str),
}

impl Rpc {
    /// `ControlService` admits no SRE (`CallerRole::Sre`).
    fn is_for(self, role: AdminRole) -> bool {
        match self {
            Self::Storage(rpc) => role_may_call(role, rpc),
            Self::Control(_) => role == AdminRole::ClusterAdmin,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Shows {
    Health,
    Nodes,
    Devices,
    Shards,
    Tenants,
    Keys,
    Audit,
    Holds,
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    shows: Shows,
    id: &'static str,
    title: &'static str,
    /// Whoever may not make all of these calls does not get the panel. What it reads besides is
    /// said in [`PANELS`].
    reads: &'static [Rpc],
    /// It shows something that no call gives and that is not for an SRE.
    admins_only: bool,
}

const fn panel(
    shows: Shows,
    id: &'static str,
    title: &'static str,
    reads: &'static [Rpc],
) -> Panel {
    let admins_only = false;
    Panel {
        shows,
        id,
        title,
        reads,
        admins_only,
    }
}

const fn for_admins(panel: Panel) -> Panel {
    let admins_only = true;
    Panel {
        admins_only,
        ..panel
    }
}

/// Besides the calls, each may read this node's copy of what the control plane has decided about
/// the nodes: which there are, which drain or are out, and who leads.
pub(crate) const PANELS: &[Panel] = &[
    // Besides: what each node has answered to `/health` and `/metrics`, which nobody needs a
    // certificate for, and the events that this node has noted from that.
    panel(
        Shows::Health,
        "health",
        "Health",
        &[Rpc::Storage("GetMaintenanceMode")],
    ),
    // Besides: what each node has answered to `/health`.
    panel(
        Shows::Nodes,
        "nodes",
        "Nodes and drains",
        &[
            Rpc::Storage("ListShards"),
            Rpc::Storage("ListForcedRemovals"),
        ],
    ),
    panel(
        Shows::Devices,
        "devices",
        "Devices and pools",
        &[
            Rpc::Storage("ListDevices"),
            Rpc::Storage("ListPools"),
            Rpc::Storage("ListRepairs"),
        ],
    ),
    panel(
        Shows::Shards,
        "shards",
        "Shards",
        &[
            Rpc::Storage("ListShards"),
            Rpc::Storage("GetSplitsByItself"),
            Rpc::Storage("GetMaintenanceMode"),
        ],
    ),
    panel(
        Shows::Tenants,
        "tenants",
        "Tenants and quotas",
        &[
            Rpc::Control("ListOrganizations"),
            Rpc::Control("ListQuotaCeilings"),
        ],
    ),
    // Besides: the epochs that this node has, and how far the retirement of old ones is.
    // `/admin/keys/status` gives the same, for the admin token.
    for_admins(panel(Shows::Keys, "keys", "Keys", &[])),
    // Besides: the system's own records in the audit log, as `/admin/audit/query` gives them for the
    // admin token.
    for_admins(panel(
        Shows::Audit,
        "audit",
        "Audit",
        &[
            Rpc::Control("ListWaitingRecords"),
            Rpc::Control("GetRecordLimits"),
        ],
    )),
    panel(
        Shows::Holds,
        "holds",
        "Holds",
        &[Rpc::Control("ListRetentionHolds")],
    ),
];

impl Panel {
    fn is_for(&self, role: AdminRole) -> bool {
        (!self.admins_only || role == AdminRole::ClusterAdmin)
            && self.reads.iter().all(|rpc| rpc.is_for(role))
    }
}

/// The handlers behind the gRPC port.
pub(crate) struct Services {
    pub(crate) storage: Arc<StorageAdminGrpc>,
    pub(crate) control: Arc<ControlGrpc>,
}

/// What the page is made from.
#[derive(Clone)]
pub(crate) struct Ui {
    pub(crate) node: UiState,
    /// Empty until the node has started: the metrics port is there before.
    pub(crate) services: Arc<OnceLock<Services>>,
    /// Where the page is on the other nodes too: the same port.
    pub(crate) port: u16,
    /// Whether it is served over TLS.
    pub(crate) tls: bool,
}

/// One look at one panel.
pub(super) struct Look<'a> {
    ui: &'a Ui,
    services: &'a Services,
    caller: &'a Caller,
    panel: &'a Panel,
}

impl Look<'_> {
    /// A request in the name of whoever looks, if the panel makes this call and the caller may.
    fn request<T>(&self, rpc: Rpc, body: T) -> Result<tonic::Request<T>, Status> {
        if !self.panel.reads.contains(&rpc) {
            let panel = self.panel.id;
            return Err(Status::internal(format!("{panel} does not read {rpc:?}")));
        }
        if !rpc.is_for(self.caller.role()) {
            return Err(Status::permission_denied("not for this role"));
        }
        let mut request = tonic::Request::new(body);
        let all = request.extensions_mut();
        match (rpc, self.caller) {
            (Rpc::Storage(rpc), Caller::Certificate { leaf, .. }) => {
                all.insert(AdminIdentity(authorize(Some(leaf), rpc)?));
            }
            (Rpc::Storage(_), Caller::WithoutTls) => {}
            (Rpc::Control(_), Caller::Certificate { leaf, .. }) => {
                let role = crate::storage_admin::control_role_for(Some(leaf));
                all.insert(AuthenticatedRole(role));
                if let Some(name) = crate::storage_admin::control_identity_for(leaf, role) {
                    all.insert(AuthenticatedIdentity(name));
                }
            }
            (Rpc::Control(_), Caller::WithoutTls) => {
                all.insert(AuthenticatedRole(CallerRole::ClusterAdmin));
            }
        }
        Ok(request)
    }
}

/// Where the page is.
pub(crate) enum Place {
    /// A cluster without TLS.
    MetricsPort,
    /// A listener of its own.
    Own(TcpListener, Arc<rustls::ServerConfig>),
    Nowhere,
}

impl Place {
    /// `tls` is that of every listener which asks for a certificate of the cluster's.
    ///
    /// # Errors
    /// Nobody can listen at `addr`.
    pub(crate) async fn take(
        tls: Option<Arc<rustls::ServerConfig>>,
        addr: Option<SocketAddr>,
    ) -> Result<Self, String> {
        let Some(tls) = tls else {
            if addr.is_some() {
                tracing::warn!(
                    "KISEKI_UI_ADDR does nothing on a cluster without TLS: the web page is at \
                     KISEKI_METRICS_ADDR"
                );
            }
            return Ok(Self::MetricsPort);
        };
        let Some(addr) = addr else {
            tracing::info!(
                "there is no web page: on a cluster with TLS, KISEKI_UI_ADDR turns it on"
            );
            return Ok(Self::Nowhere);
        };
        let listener = TcpListener::bind(addr).await;
        let listener = listener.map_err(|e| format!("KISEKI_UI_ADDR {addr}: {e}"))?;
        tracing::info!(%addr, "web page: listening, for certificates of admins and SREs");
        Ok(Self::Own(listener, tls))
    }

    /// What is under `/ui` on the metrics port. Has the listener serve, if there is one.
    pub(crate) fn page(self, mut ui: Ui, auth: super::auth::AuthConfig) -> Router {
        match self {
            Self::MetricsPort => without_tls(ui, auth),
            Self::Nowhere => elsewhere(),
            Self::Own(listener, tls) => {
                ui.port = listener.local_addr().map_or(0, |addr| addr.port());
                ui.tls = true;
                let page = with_tls(ui);
                tokio::spawn(listener::serve(listener, tls, page, listener::CONNECTIONS));
                elsewhere()
            }
        }
    }
}

/// All under `/ui`. Who gets here is for the layer around it to say: it leaves a [`Caller`].
pub(crate) fn routes(ui: Ui) -> Router {
    Router::new()
        .route("/ui", get(page))
        .route("/ui/", get(page))
        .route("/ui/panel/{id}", get(one_panel))
        .route("/ui/history", get(history))
        .route("/ui/ui.js", get(script))
        .route("/ui/ui.css", get(style))
        .route("/ui/logo.png", get(logo))
        // Here, so that it goes through the layers too.
        .route("/ui/{*rest}", get(nothing))
        .with_state(ui)
}

/// For a cluster without TLS: under the rules of `auth`, on the metrics port.
pub(crate) fn without_tls(ui: Ui, auth: super::auth::AuthConfig) -> Router {
    let rules = axum::middleware::from_fn_with_state(auth, super::auth::admin_required);
    routes(ui)
        .route_layer(Extension(Caller::WithoutTls))
        .route_layer(rules)
        .route_layer(from_fn(with_headers))
}

/// For the listener with TLS: everything there is for those whom a certificate lets in.
pub(crate) fn with_tls(ui: Ui) -> Router {
    routes(ui)
        .layer(from_fn(listener::by_certificate))
        .layer(from_fn(with_headers))
}

/// For the metrics port of a cluster with TLS.
pub(crate) fn elsewhere() -> Router {
    async fn told() -> Response {
        let why = "There is no web page at this port. KISEKI_UI_ADDR says where it is, over TLS.\n";
        (StatusCode::NOT_FOUND, why).into_response()
    }
    Router::new()
        .route("/ui", axum::routing::any(told))
        .route("/ui/{*rest}", axum::routing::any(told))
        .route("/ui/", axum::routing::any(told))
        .route_layer(from_fn(with_headers))
}

async fn with_headers(request: Request, next: Next) -> Response {
    let mut answer = next.run(request).await;
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        let value = HeaderValue::from_static(value);
        answer.headers_mut().insert(name, value);
    }
    answer
}

fn of_type(kind: &'static str, body: impl IntoResponse) -> Response {
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

async fn nothing() -> Response {
    (StatusCode::NOT_FOUND, "There is nothing here.\n").into_response()
}

async fn script() -> Response {
    let script = include_str!("../../static/ui.js");
    of_type("text/javascript; charset=utf-8", script)
}

async fn style() -> Response {
    let style = include_str!("../../static/ui.css");
    of_type("text/css; charset=utf-8", style)
}

async fn logo() -> Response {
    let logo: &'static [u8] = include_bytes!("../../static/logo.png");
    of_type("image/png", logo)
}

async fn page(State(ui): State<Ui>, Extension(caller): Extension<Caller>) -> Response {
    let role = caller.role();
    let tabs = PANELS.iter().filter(|panel| panel.is_for(role));
    let tabs = tabs.map(|panel| {
        // Both are in the source code, see `PANELS`.
        let title = Html::text(panel.title);
        Html::fixed("<a href=\"#")
            .and(Html::fixed(panel.id))
            .and(Html::fixed("\">"))
            .and(title)
            .and(Html::fixed("</a>"))
    });
    let who = match &caller {
        Caller::Certificate { role, .. } => Html::text(match role {
            AdminRole::ClusterAdmin => "You are a cluster admin.",
            AdminRole::SreOnCall => "You are an SRE on call.",
            AdminRole::SreIncidentResponse => "You are an SRE of incident response.",
        }),
        Caller::WithoutTls => Html::text("Nobody signs in here."),
    };
    let warning = if ui.tls {
        Html::default()
    } else {
        Html::within(
            "p",
            "warning",
            Html::text(
                "This cluster has no certificates. Nothing between its nodes and its clients is \
                 encrypted, and whoever gets to this page is taken for a cluster admin. That is \
                 for development only.",
            ),
        )
    };
    let node = Html::text(format!("Node {}", ui.node.node_info.node_id));
    let body = Html::fixed(include_str!("../../static/ui-head.html"))
        .and(Html::within("p", "node", node))
        .and(Html::within("p", "who", who))
        .and(Html::fixed("</header>"))
        .and(warning)
        .and(Html::within("nav", "", tabs.collect()))
        .and(Html::fixed(include_str!("../../static/ui-foot.html")));
    of_type("text/html; charset=utf-8", body.into_string())
}

async fn one_panel(
    State(ui): State<Ui>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Response {
    let Some(panel) = PANELS.iter().find(|panel| panel.id == id) else {
        return (StatusCode::NOT_FOUND, "There is no such panel.\n").into_response();
    };
    if !panel.is_for(caller.role()) {
        let why = "This panel is for cluster admins.\n";
        return (StatusCode::FORBIDDEN, why).into_response();
    }
    let Some(services) = ui.services.get() else {
        let why = "This node is still starting.\n";
        return (StatusCode::SERVICE_UNAVAILABLE, why).into_response();
    };
    let look = Look {
        ui: &ui,
        services,
        caller: &caller,
        panel,
    };
    of_type(
        "text/html; charset=utf-8",
        panels::shown(&look).await.into_string(),
    )
}

/// What the charts of `health` are drawn from: what this node has seen of all nodes that answer,
/// in the last three hours.
async fn history(State(ui): State<Ui>) -> Response {
    let seen = ui.node.diagnostics.read().await;
    let points = seen.metrics.since_hours(3.0).into_iter().map(|point| {
        let all = &point.summary;
        serde_json::json!([
            point.timestamp_ms,
            all.gateway_requests,
            all.chunk_write_bytes,
            all.chunk_read_bytes,
            point.healthy_nodes,
        ])
    });
    axum::Json(points.collect::<Vec<_>>()).into_response()
}
