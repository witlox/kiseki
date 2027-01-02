//! S3-compatible HTTP server via axum.
//!
//! Maps S3 REST API to `GatewayOps`. Runs as a separate listener
//! alongside the gRPC data-path server (ADR-019).
//!
//! Whose a request is says [`crate::s3_identity`], in a layer around all
//! others; each handler acts for that tenant.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::Router;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;

use crate::error::GatewayError;
use crate::ops::{GatewayOps, ListedPart};
use crate::recording::{moved, not_there, Edge};
use crate::s3::{
    AbortMultipartUploadRequest, CompleteMultipartUploadRequest, CreateMultipartUploadRequest,
    GetObjectRequest, PutObjectRequest, S3Gateway, UploadPartRequest,
};
use crate::s3_auth::SignedBody;
use crate::s3_identity::{Caller, PeerTenant, Refusal, S3Access};
use crate::s3_policy;
use crate::s3_recording::{recording_layer, turned_away, workflow};
use crate::s3_sts::{Exchange, Source};

/// Shared state for S3 HTTP handlers.
pub(crate) struct S3State<G: GatewayOps> {
    pub(crate) gateway: S3Gateway<G>,
    /// Who may ask, and as whom.
    pub(crate) access: S3Access,
    /// Where each request leaves its record. `None` in tests, and on a node that has no
    /// disk for them.
    pub(crate) recording: Option<Arc<Edge>>,
    exchange: Exchange,
    /// Optional `kiseki_gateway_requests_total{method,status}`
    /// counter. Wired by the runtime so `/metrics` scrapes reflect
    /// every PUT/GET/HEAD/DELETE/LIST. Tests + library users
    /// without metrics configured leave this `None` and the bump
    /// is a no-op.
    requests_total_metric: Option<Arc<prometheus::IntCounterVec>>,
    /// Optional `kiseki_gateway_request_duration_seconds{method}`
    /// histogram. Same shape as `requests_total_metric` — wired by
    /// the runtime, `None` in tests. The 2026-05-04 GCP perf cluster
    /// surfaced this as registered-but-never-observed: the histogram
    /// existed in `/metrics` with always-zero counts, leaving the
    /// read-path latency invisible. Wiring it here closes that gap.
    request_duration_metric: Option<Arc<prometheus::HistogramVec>>,
    /// ADR-008 rev 2 / ADR-014 — `NodeId → s3 host:port` resolver for
    /// 307 redirect targets. Empty in dev / test deploys; the 307 path falls
    /// back to 503 + `Retry-After` when the leader hint can't be
    /// resolved to a host.
    peers: S3Peers,
    /// ADR-008 rev 2 — `kiseki_native_topology_stale_leader_redirects_total`
    /// counter, labeled by `protocol` ("s3", "native"). Optional;
    /// metric-less deploys take a no-op bump.
    #[allow(dead_code)] // implementer-step wires the metric bump on 307
    stale_leader_redirects_total: Option<Arc<prometheus::IntCounterVec>>,
}

/// Where each node serves S3.
pub enum S3Peers {
    /// Always there.
    Fixed(HashMap<u64, String>),
    /// Where the nodes are that there are when somebody is redirected.
    Live(kiseki_common::cluster_nodes::ClusterNodes),
}

impl From<HashMap<u64, String>> for S3Peers {
    fn from(peers: HashMap<u64, String>) -> Self {
        Self::Fixed(peers)
    }
}

impl S3Peers {
    fn addr_of(&self, node: u64) -> Option<String> {
        match self {
            Self::Fixed(peers) => peers.get(&node).cloned(),
            Self::Live(nodes) => nodes.who_may_get().get(node)?.s3.clone(),
        }
    }
}

impl<G: GatewayOps> S3State<G> {
    /// Record a completed S3 request.
    ///
    /// Bumps `kiseki_gateway_requests_total{method, status}` and
    /// observes `kiseki_gateway_request_duration_seconds{method}`.
    /// `status` is the numeric HTTP status as a string ("200", "412",
    /// "500"), and `method` one of [`method_label`]'s, so there are few of
    /// both whatever a client sends. Either metric being absent is a no-op.
    fn record_request(&self, method: &str, status: u16, duration: std::time::Duration) {
        if let Some(c) = self.requests_total_metric.as_ref() {
            c.with_label_values(&[method, &status.to_string()]).inc();
        }
        if let Some(h) = self.request_duration_metric.as_ref() {
            h.with_label_values(&[method])
                .observe(duration.as_secs_f64());
        }
    }
}

/// A metric keeps every label it was ever given, and a method can be any
/// word, from a client that nobody knows yet.
fn method_label(method: &axum::http::Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "PUT" => "PUT",
        "POST" => "POST",
        "DELETE" => "DELETE",
        _ => "other",
    }
}

/// The node's clock, in milliseconds since 1970.
pub(crate) fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn refused(refusal: &Refusal) -> axum::response::Response {
    let (status, code, why) = refusal.answer();
    let mut answer = s3_error_response(status, code, why);
    if status == StatusCode::SERVICE_UNAVAILABLE {
        let soon = axum::http::HeaderValue::from_static("5");
        answer
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, soon);
    }
    answer
}

/// ADR-058 D3: says whose the request is, or refuses it. Around every layer
/// that acts on a request, and before its body is read.
async fn identity_layer<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Who asks for a key has none yet, and shows a token instead (ADR-059 D4).
    if req.method() == axum::http::Method::POST && req.uri().path() == "/" {
        let keys = state.access.keys();
        return state.exchange.answer(keys, req, now_ms()).await;
    }
    let peer = req.extensions().get::<PeerTenant>().copied();
    let head = (req.method(), req.uri(), req.headers());
    match state.access.caller(head, peer, now_ms()).await {
        Ok(caller) => {
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        Err(refusal) => {
            tracing::warn!(code = refusal.answer().1, "S3: a request was refused");
            let certified = peer.and_then(|peer| peer.caller(now_ms()));
            if let (Some(edge), Some(caller)) = (&state.recording, certified) {
                turned_away(edge, &caller, head).await;
            }
            refused(&refusal)
        }
    }
}

/// The S3 API for one tenant: every request is `tenant`'s, signed or not.
pub fn s3_router<G: GatewayOps + Send + Sync + 'static>(
    gateway: S3Gateway<G>,
    tenant: OrgId,
) -> Router {
    let access = S3Access::Everybody(tenant);
    s3_router_with_peers(gateway, access, None, None, None, HashMap::new(), None)
}

/// The S3 API for whom `access` admits. `peers` has where each node
/// serves S3 (ADR-008 rev 2, ADR-014);
/// the 307 path falls back to 503 when the leader hint can't be
/// resolved.
#[allow(clippy::implicit_hasher)] // HashMap default hasher is fine for the small peer map
pub fn s3_router_with_peers<G: GatewayOps + Send + Sync + 'static>(
    gateway: S3Gateway<G>,
    access: S3Access,
    recording: Option<Arc<Edge>>,
    requests_total: Option<Arc<prometheus::IntCounterVec>>,
    request_duration: Option<Arc<prometheus::HistogramVec>>,
    peers: impl Into<S3Peers>,
    stale_leader_redirects_total: Option<Arc<prometheus::IntCounterVec>>,
) -> Router {
    let state = Arc::new(S3State {
        gateway,
        access,
        recording,
        exchange: Exchange::default(),
        requests_total_metric: requests_total,
        request_duration_metric: request_duration,
        peers: peers.into(),
        stale_leader_redirects_total,
    });

    // Per-request middleware that records `kiseki_gateway_requests_
    // total{method, status}` on every response. Wrapping at the
    // router level means every PUT/GET/HEAD/DELETE/LIST/POST is
    // counted exactly once without each handler having to remember
    // to record. The PUT handler additionally records on its
    // pre-routing 412 path because the conditional-write helper
    // returns before reaching the middleware (outermost).
    let metric_state = state.clone();
    let metric_layer = axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let metric_state = metric_state.clone();
            async move {
                let method = method_label(req.method());
                let started = std::time::Instant::now();
                let response = next.run(req).await;
                metric_state.record_request(method, response.status().as_u16(), started.elapsed());
                response
            }
        },
    );

    let of_bucket = || {
        get(list_objects::<G>)
            .put(create_bucket::<G>)
            .delete(delete_bucket::<G>)
            .head(head_bucket::<G>)
    };
    Router::new()
        .route("/", get(list_buckets::<G>))
        .route("/{bucket}", of_bucket())
        .route("/{bucket}/", of_bucket())
        // Wildcard match on `{*key}` rather than `{key}` so keys
        // with embedded slashes (the conventional S3 pseudo-directory
        // shape — e.g. `del/should-be-gone.bin`, `logs/2026/05/x.bin`)
        // route correctly. Without the wildcard axum 0.8 treats the
        // first segment after the bucket as the entire `{key}` and
        // the URL fails to match, returning a 404 at the router
        // level before any handler runs.
        .route(
            "/{bucket}/{*key}",
            put(put_or_upload_part::<G>)
                .get(get_object::<G>)
                .head(head_object::<G>)
                .delete(delete_or_abort::<G>)
                .post(post_multipart::<G>),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            perspective_layer::<G>,
        ))
        .layer(axum::middleware::from_fn(question_layer))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            recording_layer::<G>,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            identity_layer::<G>,
        ))
        .layer(metric_layer)
        // S3 single-PUT cap. AWS allows 5 GiB per PutObject; clients
        // chunk larger objects via multipart upload. axum's default
        // body limit (2 MiB) is far too small even for a small
        // training-dataset shard. Set to 5 GiB to match AWS while
        // letting the gateway's own multipart dispatch handle the
        // large-object path. Disabling the limit entirely is unsafe
        // (DoS via memory exhaustion).
        .layer(DefaultBodyLimit::max(5 * 1024 * 1024 * 1024))
        .with_state(state)
}

/// What may be in the query of every kind of request: a signature, and what an
/// SDK says of itself. A signed URL can carry in its query what is a header
/// otherwise. `x-amz-copy-source` there makes another request of a PUT, and
/// `x-amz-checksum-sha256` limits what it may store: neither says nothing.
fn says_nothing(name: &str, value: &str) -> bool {
    let name = name.to_ascii_lowercase();
    match name.strip_prefix("x-amz-") {
        Some("content-sha256") => value == "UNSIGNED-PAYLOAD",
        Some(of_amazon) => matches!(
            of_amazon,
            "algorithm"
                | "credential"
                | "date"
                | "expires"
                | "security-token"
                | "signature"
                | "signedheaders"
                | "user-agent"
                | "checksum-mode"
                | "checksum-algorithm"
                | "sdk-checksum-algorithm"
        ),
        None => {
            name.starts_with("x-") || matches!(&*name, "awsaccesskeyid" | "signature" | "expires")
        }
    }
}

/// Whether we look at `name` in the query of this request.
fn is_read(method: &axum::http::Method, of_object: bool, name: &str, value: &str) -> bool {
    match (method.as_str(), of_object) {
        ("GET", false) => {
            matches!(name, "location" | "versioning" | s3_policy::QUERY)
                || crate::s3_list::QUERY.contains(&name)
        }
        ("PUT" | "DELETE", false) => name == s3_policy::QUERY,
        // There are no versions, and `null` is the one without a name. The
        // headers that a `response-` asks for are not set.
        ("GET" | "HEAD", true) => {
            (name == "versionId" && value == "null") || name.starts_with("response-")
        }
        ("PUT", true) => matches!(name, "uploadId" | "partNumber"),
        ("POST", true) => matches!(name, "uploads" | "uploadId"),
        ("DELETE", true) => name == "uploadId" || (name == "versionId" && value == "null"),
        _ => false,
    }
}

/// Refuse a request with something in its query that we do not look at.
///
/// `?tagging`, `?acl` and others make of a PUT, a GET or a DELETE another
/// request. Taken for one without, it overwrites or deletes the object.
async fn question_layer(
    params: Result<axum::extract::RawPathParams, axum::extract::rejection::RawPathParamsRejection>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let has = |name| params.iter().any(|p| p.iter().any(|(n, _)| n == name));
    if has("bucket") {
        let query = match Query::<Vec<(String, String)>>::try_from_uri(req.uri()) {
            Ok(Query(query)) => query,
            Err(e) => return e.into_response(),
        };
        let unread = |(name, value): &&(String, String)| {
            !says_nothing(name, value) && !is_read(req.method(), has("key"), name, value)
        };
        if let Some((name, _)) = query.iter().find(unread) {
            return not_implemented(&format!("?{name} is not supported in this request"));
        }
        // One without the other would store the part as the object.
        let given = |name| query.iter().any(|(n, _)| n == name);
        if req.method() == axum::http::Method::PUT && given("uploadId") != given("partNumber") {
            let why = "a part has an uploadId and a partNumber";
            return s3_error_response(StatusCode::BAD_REQUEST, "InvalidArgument", why);
        }
    }
    next.run(req).await
}

/// The perspective sequence a client holds (ADR-014, I-V5): on the answer to
/// a write, and presented on a later request.
pub const PERSPECTIVE_HEADER: &str = "x-kiseki-perspective";

/// I-V5, for every S3 request in one place. A read that presents a
/// perspective sequence is answered only from a store that covers the writes
/// it stands for, a write that presents one is ordered after it, and an
/// acknowledged write answers with one to present. DELETE
/// counts as a read: it resolves a name, and a lagging node would find
/// nothing to delete. A sequence that does not parse is refused, not ignored.
async fn perspective_layer<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    params: Result<axum::extract::RawPathParams, axum::extract::rejection::RawPathParamsRejection>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::Method;
    let method = req.method().clone();
    let writes = matches!(method, Method::PUT | Method::POST | Method::DELETE);
    // The router's decoded parameter, as the handlers see it: a bucket read
    // from the raw path would miss one that is percent-encoded.
    let bucket = params.as_ref().ok().and_then(|p| {
        p.iter()
            .find_map(|(name, value)| (name == "bucket").then_some(value))
    });
    if let Some(presented) = req.headers().get(PERSPECTIVE_HEADER) {
        let parsed = presented
            .to_str()
            .ok()
            .and_then(|v| v.parse::<kiseki_log::intent::PerspectiveSeq>().ok());
        let Some(presented) = parsed else {
            return s3_error_response(
                StatusCode::BAD_REQUEST,
                "InvalidArgument",
                "x-kiseki-perspective is not a value this service returned",
            );
        };
        if writes {
            if let Err(e) = state.gateway.observe_perspective(presented) {
                return gateway_error_fallback(e);
            }
        }
        let reads = matches!(method, Method::GET | Method::HEAD | Method::DELETE);
        if let Some(bucket) = bucket.filter(|_| reads) {
            let ns_id = namespace_from_bucket(bucket);
            if let Err(e) = state.gateway.presented_read_floor(ns_id).await {
                return gateway_error_fallback(e);
            }
        }
    }
    let mut response = next.run(req).await;
    if writes && response.status().is_success() {
        // Taken after the write was acknowledged, so not below its sequence.
        let held = state.gateway.perspective_now().map(|seq| seq.to_string());
        if let Some(value) = held.and_then(|v| axum::http::HeaderValue::try_from(v).ok()) {
            response.headers_mut().insert(PERSPECTIVE_HEADER, value);
        }
    }
    response
}

/// ADR-008 rev 2 / ADR-014 — emit a `307 Temporary Redirect` toward
/// the cached shard leader when a write-side handler trips
/// `LeaderUnavailable{leader_hint=Some(node_id)}`. Read-side handlers
/// (GET, HEAD, LIST) fall back to `503 Service Unavailable` with
/// `Retry-After: 1` because reads SHOULD succeed locally per ADR-040
/// §D6.3 — a `LeaderUnavailable` on a read is a bug, not a routing
/// hint.
///
/// `request_scheme` MUST be the current request's URI scheme ("http"
/// or "https") to avoid the TLS-downgrade vector (adversary finding
/// S3). `peers` maps `NodeId` → "host:port" for the cluster;
/// an empty or stale map falls back to 503 (adversary finding S6 +
/// closure of the unresolvable-hint case).
///
/// `metric` (optional) is bumped with labels `(protocol="s3",
/// tenant="<tenant_label>")` per ADR-008 rev 2 §"Observability".
/// `tenant_label` should be the `SigV4`-resolved tenant UUID string
/// for authenticated requests, or `"unauthenticated"` when no
/// `SigV4` validation succeeded (no `Authorization` header,
/// malformed header, signature mismatch, etc.). This closes Step C
/// gate-1 finding S8 — the legacy `"unknown"` placeholder is no
/// longer emitted.
#[allow(clippy::too_many_arguments)] // tenant_label is a deliberate add-on for S8
fn leader_unavailable_response(
    method: &axum::http::Method,
    request_scheme: &str,
    request_path_and_query: &str,
    _shard_id: kiseki_common::ids::ShardId,
    leader_hint: Option<u64>,
    peers: Option<&S3Peers>,
    metric: Option<&prometheus::IntCounterVec>,
    tenant_label: &str,
) -> axum::response::Response {
    // Finding S6: GET / HEAD / OPTIONS / LIST MUST NOT 307. Reads
    // can be served by any node with composition state (ADR-040
    // §D6.3). The 307 path is write-only.
    let is_write = matches!(
        *method,
        axum::http::Method::PUT
            | axum::http::Method::POST
            | axum::http::Method::DELETE
            | axum::http::Method::PATCH
    );
    if !is_write {
        return service_unavailable_with_retry_after();
    }

    let Some(leader) = leader_hint else {
        // Mid-election: no peer to redirect to. 503 + Retry-After.
        return service_unavailable_with_retry_after();
    };
    let Some(peer_addr) = peers.and_then(|peers| peers.addr_of(leader)) else {
        // Leader not in peer map (e.g. evicted node still in the
        // shard map). Fall back to 503.
        return service_unavailable_with_retry_after();
    };

    // Bump the metric. The tenant label is the SigV4-resolved tenant
    // UUID when present, else `"unauthenticated"` for requests with no
    // (or invalid) SigV4 auth.
    if let Some(c) = metric {
        c.with_label_values(&["s3", tenant_label]).inc();
    }

    let location = format!("{request_scheme}://{peer_addr}{request_path_and_query}");
    let mut resp = (axum::http::StatusCode::TEMPORARY_REDIRECT, String::new()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    }
    // Finding S5 — NOT emitting Retry-After on the 307 (RFC 9110
    // §10.2.3 is delta-seconds only; client-side retry policy
    // carries any sub-second jitter).
    resp
}

/// The tenant in a metric's label: `"unauthenticated"` where nobody shows who
/// they are, which is without TLS.
fn tenant_label(caller: &Caller) -> String {
    let known = caller.known_as().map(|tenant| tenant.0.to_string());
    known.unwrap_or_else(|| "unauthenticated".to_owned())
}

/// The response for a gateway error no handler arm claims.
/// `ServiceUnavailable` is 503 + `Retry-After: 5` on every path: the
/// hydrator's halt mode (ADR-040 §D6.3 + I-2) and a node that has not
/// yet obtained its system master key (GH #109) are both transient and
/// node-local, so load balancers route around the node and the client
/// retries. A crypto-shredded tenant is 410: gone, and no retry helps.
/// Everything else is a 500.
pub(crate) fn gateway_error_fallback(e: crate::error::GatewayError) -> axum::response::Response {
    match e {
        GatewayError::ServiceUnavailable(msg) => {
            let mut resp = s3_error_response(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "ServiceUnavailable",
                &msg,
            );
            if let Ok(v) = axum::http::HeaderValue::try_from("5") {
                resp.headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, v);
            }
            resp
        }
        e @ GatewayError::QuotaExceeded => s3_error_response(
            axum::http::StatusCode::INSUFFICIENT_STORAGE,
            "QuotaExceeded",
            &e.to_string(),
        ),
        GatewayError::TenantShredded(msg) => {
            s3_error_response(axum::http::StatusCode::GONE, "TenantShredded", &msg)
        }
        GatewayError::AlreadyExists(msg) => s3_error_response(
            axum::http::StatusCode::CONFLICT,
            "ObjectExistsAsDirectory",
            &msg,
        ),
        GatewayError::InvalidArgument(msg) => {
            s3_error_response(axum::http::StatusCode::BAD_REQUEST, "InvalidArgument", &msg)
        }
        e @ GatewayError::NameTooLong => s3_error_response(
            axum::http::StatusCode::BAD_REQUEST,
            "KeyTooLongError",
            &e.to_string(),
        ),
        GatewayError::AccessDenied => s3_error_response(
            axum::http::StatusCode::FORBIDDEN,
            "AccessDenied",
            "Access Denied",
        ),
        e @ GatewayError::RightsListFull => s3_error_response(
            axum::http::StatusCode::BAD_REQUEST,
            "InvalidRequest",
            &e.to_string(),
        ),
        // Another tenant's bucket is answered as one that is not there (I-T1).
        GatewayError::NamespaceNotFound(_) | GatewayError::AuthenticationFailed(_) => {
            no_such_bucket()
        }
        GatewayError::OperationNotSupported(why) => s3_error_response(
            axum::http::StatusCode::NOT_IMPLEMENTED,
            "NotImplemented",
            &why,
        ),
        other => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            other.to_string(),
        )
            .into_response(),
    }
}

/// 503 + `Retry-After: 1` body for write-side fallback and
/// read-side `LeaderUnavailable` responses. The header is
/// integer-seconds per RFC 9110 §10.2.3.
#[allow(dead_code)] // wired into handlers in the GREEN commit
fn service_unavailable_with_retry_after() -> axum::response::Response {
    let mut resp = s3_error_response(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable",
        "shard leader unavailable; retry against another node",
    );
    if let Ok(v) = axum::http::HeaderValue::try_from("1") {
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, v);
    }
    resp
}

/// Query params for PUT — distinguishes `PutObject` from `UploadPart`.
#[derive(serde::Deserialize, Default)]
struct PutParams {
    #[serde(rename = "uploadId")]
    upload_id: Option<String>,
    #[serde(rename = "partNumber")]
    part_number: Option<u32>,
}

#[allow(clippy::too_many_lines)] // S8 tenant resolution + 307 arms across UploadPart + PutObject
async fn put_or_upload_part<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    axum::extract::OriginalUri(original_uri): axum::extract::OriginalUri,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<PutParams>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let ns_id = namespace_from_bucket(&bucket);
    let request_scheme = request_scheme(&caller, &original_uri, &headers);
    let request_path_and_query = original_uri
        .path_and_query()
        .map_or_else(|| format!("/{bucket}/{key}"), |pq| pq.as_str().to_owned());

    let tenant_label = tenant_label(&caller);
    let peers = caller.redirects(&state.peers);

    // Without a body it would store an empty object, or an empty part.
    if headers.contains_key("x-amz-copy-source") {
        return not_implemented("copying an object is not supported");
    }

    // The hash of a large body takes seconds.
    let (asked, signed) = (headers.clone(), caller.body());
    let judged =
        tokio::task::spawn_blocking(move || crate::s3_body::object_bytes(&asked, body, signed));
    let body = match judged.await {
        Ok(Ok(body)) => body,
        Ok(Err((status, code, why))) => return s3_error_response(status, code, &why),
        Err(e) => return gateway_error_fallback(GatewayError::Upstream(e.to_string())),
    };
    if let Err(refusal) = state.access.still(&caller).await {
        return refused(&refusal);
    }

    moved(body.len() as u64);

    // If uploadId + partNumber present, this is UploadPart.
    if let (Some(upload_id), Some(part_number)) = (params.upload_id, params.part_number) {
        let req = UploadPartRequest {
            who: caller.who.clone(),
            namespace_id: ns_id,
            key,
            upload_id,
            part_number,
            body: body.to_vec(),
        };
        return match state.gateway.upload_part(&req).await {
            Ok(resp) => (
                StatusCode::OK,
                [("etag", format!("\"{}\"", resp.etag))],
                String::new(),
            )
                .into_response(),
            Err(GatewayError::NotFound(why)) => no_such_upload(&why),
            Err(GatewayError::LeaderUnavailable {
                shard_id,
                leader_hint,
            }) => leader_unavailable_response(
                &axum::http::Method::PUT,
                &request_scheme,
                &request_path_and_query,
                shard_id,
                leader_hint,
                peers,
                state.stale_leader_redirects_total.as_deref(),
                &tenant_label,
            ),
            Err(GatewayError::ForwardToLeader {
                shard_id,
                leader_node_id,
            }) => leader_unavailable_response(
                &axum::http::Method::PUT,
                &request_scheme,
                &request_path_and_query,
                shard_id,
                Some(leader_node_id.0),
                peers,
                state.stale_leader_redirects_total.as_deref(),
                &tenant_label,
            ),
            Err(e) => gateway_error_fallback(e),
        };
    }

    // Capture Content-Type for later round-trip on GET (RFC 6838).
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let conditional = match write_condition(&headers) {
        Ok(conditional) => conditional,
        Err(answer) => return *answer,
    };

    // ADR-021: optional workflow correlation header.
    // `x-kiseki-workflow-ref: <uuid>` lets a tenant tag a write so
    // the advisory subsystem can correlate it with an active
    // workflow. Validated by the gateway against its shared
    // WorkflowTable; the result becomes a counter tick. Per I-WA1
    // the header is advisory and never blocks the write.
    let workflow_ref = workflow(&headers).map(uuid::Uuid::into_bytes);

    // Regular PutObject — Content-Type is persisted on the
    // composition (ADV-PA-4: store-side metadata, not per-instance
    // HashMap). Survives across gateway instances + restart. The
    // URL `key` becomes the bucket-scoped name binding so subsequent
    // GET / HEAD / DELETE / LIST against the same key resolve to
    // this composition.
    let result = state
        .gateway
        .put_object(PutObjectRequest {
            who: caller.who.clone(),
            namespace_id: ns_id,
            body: body.to_vec(),
            content_type,
            key: Some(key),
            conditional,
            workflow_ref,
        })
        .await;
    match result {
        Ok(resp) => (
            StatusCode::OK,
            [("etag", format!("\"{}\"", resp.etag))],
            String::new(),
        )
            .into_response(),
        Err(GatewayError::PreconditionFailed(msg)) => {
            tracing::debug!(error = %msg, "S3 PUT: precondition failed → 412");
            (StatusCode::PRECONDITION_FAILED, msg).into_response()
        }
        Err(GatewayError::ReadOnlyNamespace) => {
            (StatusCode::FORBIDDEN, "namespace is read-only").into_response()
        }
        Err(GatewayError::InsufficientStorage(msg)) => {
            tracing::warn!(error = %msg, "S3 PUT: storage pool full → 507");
            s3_error_response(
                StatusCode::INSUFFICIENT_STORAGE,
                "InsufficientStorage",
                "The storage pool is full; no space to write the object.",
            )
        }
        Err(GatewayError::NotFound(msg)) => (StatusCode::NOT_FOUND, msg).into_response(),
        Err(GatewayError::LeaderUnavailable {
            shard_id,
            leader_hint,
        }) => leader_unavailable_response(
            &axum::http::Method::PUT,
            &request_scheme,
            &request_path_and_query,
            shard_id,
            leader_hint,
            peers,
            state.stale_leader_redirects_total.as_deref(),
            &tenant_label,
        ),
        // ADR-042 §4 / ADR-014 — `GatewayError::ForwardToLeader` is the
        // definite-leader sibling of `LeaderUnavailable`: the openraft
        // follower surfaced a concrete `leader_node_id` hint via the
        // `write_with_forwarding` chain. Re-use the 307 helper with
        // `Some(leader_node_id.0)` so the same scheme-preserving,
        // method-gated path applies (write-only redirect, peer-map
        // lookup, optional metric bump), per ADR-042 §4.
        Err(GatewayError::ForwardToLeader {
            shard_id,
            leader_node_id,
        }) => leader_unavailable_response(
            &axum::http::Method::PUT,
            &request_scheme,
            &request_path_and_query,
            shard_id,
            Some(leader_node_id.0),
            peers,
            state.stale_leader_redirects_total.as_deref(),
            &tenant_label,
        ),
        Err(e) => gateway_error_fallback(e),
    }
}

/// ADR-008 rev 2 / adversary finding S3 — resolve the request's
/// URI scheme to preserve TLS / non-TLS in the 307 redirect
/// Location header. Over TLS it is "https", whatever a header says
/// (ADR-058 D3): the client would send its body again in the clear.
/// Without TLS it falls back to:
///   1. `original_uri.scheme_str()` — set when the gateway sits
///      behind a TLS-terminating proxy that forwards `X-Forwarded-Proto`
///      *as* the scheme. Axum exposes the parsed URI here.
///   2. `X-Forwarded-Proto` header (standard reverse-proxy convention).
///   3. "http" — sane default for plain-listener deploys.
fn request_scheme(caller: &Caller, uri: &axum::http::Uri, headers: &HeaderMap) -> String {
    if caller.over_tls() {
        return "https".to_owned();
    }
    if let Some(scheme) = uri.scheme_str() {
        return scheme.to_owned();
    }
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
    {
        return proto.to_owned();
    }
    "http".to_owned()
}

/// The condition on a PUT, or the answer to one that is not carried out. A
/// condition that we do not understand never makes an unconditional write.
fn write_condition(
    headers: &HeaderMap,
) -> Result<Option<crate::ops::WriteConditional>, Box<axum::response::Response>> {
    use crate::ops::WriteConditional::{IfMatch, IfNoneMatch};
    let header = |name| {
        let mut all = headers.get_all(name).iter();
        let one = all.next().map(|v| v.to_str().unwrap_or_default().trim());
        let several = all.next().is_some() || one.is_some_and(|v| v.contains(','));
        (one, several)
    };
    let refused = |status, code, why| Err(Box::new(s3_error_response(status, code, why)));
    let unsupported = |why| Err(Box::new(not_implemented(why)));
    match (header("if-none-match"), header("if-match")) {
        ((None, _), (None, _)) => Ok(None),
        ((Some("*"), false), (None, _)) => Ok(Some(IfNoneMatch)),
        ((Some(_), _), (None, _)) => unsupported("a PUT takes If-None-Match with * only"),
        ((None, _), (Some("*"), _) | (_, true)) => {
            unsupported("a PUT takes If-Match with one ETag only")
        }
        ((None, _), (Some(etag), false)) => match uuid::Uuid::parse_str(etag.trim_matches('"')) {
            Ok(object) => Ok(Some(IfMatch(CompositionId(object)))),
            // No object has that one.
            Err(_) => refused(
                StatusCode::PRECONDITION_FAILED,
                "PreconditionFailed",
                "the object does not have this ETag",
            ),
        },
        _ => unsupported("a PUT takes one of If-Match and If-None-Match"),
    }
}

pub(crate) fn not_implemented(why: &str) -> axum::response::Response {
    s3_error_response(StatusCode::NOT_IMPLEMENTED, "NotImplemented", why)
}

fn no_such_bucket() -> axum::response::Response {
    s3_error_response(
        StatusCode::NOT_FOUND,
        "NoSuchBucket",
        "The specified bucket does not exist.",
    )
}

fn no_such_upload(why: &str) -> axum::response::Response {
    s3_error_response(StatusCode::NOT_FOUND, "NoSuchUpload", why)
}

/// Whether a request that we carry out without looking has a condition.
fn has_condition(headers: &HeaderMap) -> bool {
    headers.contains_key("if-match") || headers.contains_key("if-none-match")
}

/// The answer to a GET whose conditions the object with this `etag` does not
/// meet.
fn read_condition_unmet(headers: &HeaderMap, etag: &str) -> Option<StatusCode> {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    // Conditional: If-None-Match → 304 Not Modified.
    if header("if-none-match").is_some_and(|inm| inm == etag || inm == "*") {
        return Some(StatusCode::NOT_MODIFIED);
    }
    // Conditional: If-Match → 412 Precondition Failed.
    if header("if-match").is_some_and(|im| im != etag && im != "*") {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    None
}

/// The same for the conditions on the time it was written. One on the `ETag`
/// says more, and goes first (RFC 9110 §13.2.2).
fn read_date_unmet(headers: &HeaderMap, written_ms: Option<u64>) -> Option<StatusCode> {
    // A date has seconds.
    let written = written_ms? / 1000;
    let unless = |name, etag| {
        let date = headers.get(name).filter(|_| !headers.contains_key(etag))?;
        httpdate_to_epoch(date.to_str().ok()?)
    };
    if unless("if-unmodified-since", "if-match").is_some_and(|date| written > date) {
        return Some(StatusCode::PRECONDITION_FAILED);
    }
    if unless("if-modified-since", "if-none-match").is_some_and(|date| written <= date) {
        return Some(StatusCode::NOT_MODIFIED);
    }
    None
}

/// Whether a client with the start of an object can have the rest of this one
/// (RFC 9110 §13.1.5). If not, it gets the whole.
fn is_same_as_begun(headers: &HeaderMap, etag: &str, written_ms: Option<u64>) -> bool {
    let Some(begun) = headers.get("if-range") else {
        return true;
    };
    let Ok(begun) = begun.to_str() else {
        return false;
    };
    begun == etag
        || httpdate_to_epoch(begun).is_some_and(|date| Some(date) == written_ms.map(|w| w / 1000))
}

/// The value of a `Last-Modified` header.
fn last_modified(written_ms: Option<u64>) -> Option<axum::http::HeaderValue> {
    let since = std::time::Duration::from_millis(written_ms?);
    let date = httpdate::fmt_http_date(std::time::UNIX_EPOCH.checked_add(since)?);
    axum::http::HeaderValue::from_str(&date).ok()
}

/// Read the object that a URL's key leads to; `None` if it leads to none.
///
/// A key is a name, also if it looks like an object's id: whoever remembers
/// the `ETag` of a version that was replaced does not reach it (ADR-059 D1).
async fn read_by_key<G, T, R>(
    state: &S3State<G>,
    (who, ns_id): (&Requester, NamespaceId),
    key: &str,
    read: impl Fn(CompositionId) -> R,
) -> Result<Option<(CompositionId, T)>, GatewayError>
where
    G: GatewayOps + Send + Sync + 'static,
    R: std::future::Future<Output = Result<T, GatewayError>>,
{
    let lookup = || state.gateway.lookup_object_by_name(who, ns_id, key);
    crate::ops::read_named(lookup, &read).await
}

#[allow(clippy::too_many_lines)]
async fn get_object<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    Path((bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let ns_id = namespace_from_bucket(&bucket);
    let read = |id: CompositionId| {
        let unmet = read_condition_unmet(&headers, &format!("\"{}\"", id.0));
        let gateway = &state.gateway;
        let who = caller.who.clone();
        async move {
            if let Some(status) = unmet {
                return Ok(Err(status));
            }
            let request = GetObjectRequest {
                who,
                namespace_id: ns_id,
                composition_id: id,
            };
            gateway.get_object(request).await.map(Ok)
        }
    };
    let (comp_id, answer) = match read_by_key(&state, (&caller.who, ns_id), &key, read).await {
        Ok(Some(found)) => found,
        // Clause (R): only the store saying there is no such object is "no
        // such key". One whose data cannot be read is not absent.
        // I-T1: another tenant's object is told no differently.
        Ok(None) | Err(GatewayError::NotFound(_) | GatewayError::NamespaceNotFound(_)) => {
            return s3_error_response(
                StatusCode::NOT_FOUND,
                "NoSuchKey",
                "The specified key does not exist.",
            );
        }
        Err(e) => return gateway_error_fallback(e),
    };
    let resp = match answer {
        Ok(resp) => resp,
        Err(status) => return status.into_response(),
    };
    if let Some(status) = read_date_unmet(&headers, resp.written_ms) {
        return status.into_response();
    }
    let etag = format!("\"{}\"", comp_id.0);
    let modified = last_modified(resp.written_ms);

    // Content-Type is persisted on the composition (ADV-PA-4).
    // Both legs of the (bucket, key) URL are now backed by the
    // same `Composition.content_type` field, so multi-gateway
    // PUT→GET preserves the header.
    let stored_ct = resp.content_type.clone();
    let _ = (&bucket, &key); // path components retained for logs / future routing
    let body_bytes: Vec<u8> = resp.body;

    // RFC 9110 §14 — Range support.
    if let Some(range_hdr) = headers
        .get(axum::http::header::RANGE)
        .filter(|_| is_same_as_begun(&headers, &etag, resp.written_ms))
        .and_then(|v| v.to_str().ok())
    {
        match parse_byte_range(range_hdr, body_bytes.len()) {
            Some(RangeResult::Single { start, end }) => {
                use axum::http::header::{
                    CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED,
                };
                use axum::http::HeaderValue;
                let slice = body_bytes[start..=end].to_vec();
                let slice_len = slice.len();
                moved(slice_len as u64);
                let total_len = body_bytes.len();
                let mut resp = (StatusCode::PARTIAL_CONTENT, slice).into_response();
                let h = resp.headers_mut();
                h.insert(CONTENT_LENGTH, HeaderValue::from(slice_len));
                if let Ok(v) = HeaderValue::from_str(&etag) {
                    h.insert(ETAG, v);
                }
                if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total_len}")) {
                    h.insert(CONTENT_RANGE, v);
                }
                if let Some(modified) = modified {
                    h.insert(LAST_MODIFIED, modified);
                }
                if let Some(ct) = stored_ct {
                    if let Ok(v) = HeaderValue::from_str(&ct) {
                        h.insert(CONTENT_TYPE, v);
                    }
                }
                return resp;
            }
            Some(RangeResult::Unsatisfiable) | None => {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            }
        }
    }

    moved(body_bytes.len() as u64);
    // Construct headers via static `HeaderName` constants
    // and `HeaderValue::from(<u64>)` for the content-length
    // (infallible). The previous shape allocated 5 Strings
    // per response (header names + values via `to_string()`)
    // and routed through 4-5 fallible `try_from` parses.
    let mut answer =
        build_get_response_with_headers(body_bytes, resp.content_length, &etag, stored_ct);
    if let Some(modified) = modified {
        let header = axum::http::header::LAST_MODIFIED;
        answer.headers_mut().insert(header, modified);
    }
    answer
}

/// RFC 9110 §14.1.2 — parsed Range request result.
enum RangeResult {
    Single { start: usize, end: usize },
    Unsatisfiable,
}

/// Parse an RFC 9110 §14.1.2 `Range:` header value. Supports
/// `bytes=N-M`, `bytes=-N` (suffix), and `bytes=N-`. Multi-range
/// (`bytes=A-B,C-D`) is rejected with `Unsatisfiable` — kiseki does
/// not implement `multipart/byteranges` responses.
fn parse_byte_range(value: &str, len: usize) -> Option<RangeResult> {
    let trimmed = value.trim();
    let spec = trimmed.strip_prefix("bytes=")?;
    if spec.contains(',') {
        // Multi-range — return Unsatisfiable so the caller emits 416.
        return Some(RangeResult::Unsatisfiable);
    }
    let (first, last) = spec.split_once('-')?;
    let (start, end) = if first.is_empty() {
        // Suffix range: bytes=-N → last N bytes.
        let n: usize = last.parse().ok()?;
        if n == 0 || len == 0 {
            return Some(RangeResult::Unsatisfiable);
        }
        let start = len.saturating_sub(n);
        (start, len - 1)
    } else if last.is_empty() {
        let s: usize = first.parse().ok()?;
        if s >= len {
            return Some(RangeResult::Unsatisfiable);
        }
        (s, len - 1)
    } else {
        let s: usize = first.parse().ok()?;
        let e: usize = last.parse().ok()?;
        if s > e || s >= len {
            return Some(RangeResult::Unsatisfiable);
        }
        (s, e.min(len - 1))
    };
    Some(RangeResult::Single { start, end })
}

/// Convert an HTTP-date (RFC 9110 §5.6.7 / RFC 7231) to a Unix
/// timestamp. Delegates to the `httpdate` crate which handles the
/// three legacy syntaxes (IMF-fixdate, RFC 850, asctime) the spec
/// allows. The previous in-house year-only parser failed for any
/// current-decade date (boto3, curl, etc.) — see ADV-PA-3.
fn httpdate_to_epoch(value: &str) -> Option<u64> {
    let parsed = httpdate::parse_http_date(value.trim()).ok()?;
    parsed
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// AWS S3-style XML error response.
///
/// Per the S3 REST API, error bodies are
/// `<?xml version="1.0" encoding="UTF-8"?><Error><Code>...</Code><Message>...</Message></Error>`.
/// Plain-text error bodies will confuse SDK clients that try to
/// parse the XML. Use this helper for any error path that AWS
/// documents an error code for.
/// Build a 200 OK GET response with content-length / etag /
/// optional content-type headers, using the static `HeaderName`
/// constants + `HeaderValue::from(<u64>)` so the per-response
/// allocation count is one body + one optional content-type
/// String parse, instead of the previous 5-String + 5-`try_from`
/// loop.
fn build_get_response_with_headers(
    body: Vec<u8>,
    content_length: u64,
    etag: &str,
    content_type: Option<String>,
) -> axum::response::Response {
    use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG};
    use axum::http::HeaderValue;
    let mut response = (StatusCode::OK, body).into_response();
    let h = response.headers_mut();
    h.insert(CONTENT_LENGTH, HeaderValue::from(content_length));
    if let Ok(v) = HeaderValue::from_str(etag) {
        h.insert(ETAG, v);
    }
    if let Some(ct) = content_type {
        if let Ok(v) = HeaderValue::from_str(&ct) {
            h.insert(CONTENT_TYPE, v);
        }
    }
    response
}

pub(crate) fn s3_error_response(
    status: StatusCode,
    code: &str,
    message: &str,
) -> axum::response::Response {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <Error><Code>{code}</Code><Message>{}</Message></Error>",
        xml_text(message)
    );
    (status, [("content-type", "application/xml")], xml).into_response()
}

async fn head_object<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    Path((bucket, key)): Path<(String, String)>,
    asked: HeaderMap,
) -> impl IntoResponse {
    let ns_id = namespace_from_bucket(&bucket);
    let read = |id| state.gateway.attributes(&caller.who, ns_id, id);
    // I-CS2 / clause (R): a node that cannot answer says so, never
    // "absent". Nor does a failed lookup (I-L7).
    match read_by_key(&state, (&caller.who, ns_id), &key, read).await {
        Ok(Some((id, resp))) => {
            let etag = format!("\"{}\"", id.0);
            let unmet = read_condition_unmet(&asked, &etag);
            if let Some(status) = unmet.or_else(|| read_date_unmet(&asked, resp.written_ms)) {
                return status.into_response();
            }
            let headers = [("content-length", resp.size.to_string()), ("etag", etag)];
            let mut answer = (StatusCode::OK, headers).into_response();
            if let Some(modified) = last_modified(resp.written_ms) {
                let header = axum::http::header::LAST_MODIFIED;
                answer.headers_mut().insert(header, modified);
            }
            answer
        }
        Ok(None)
        | Err(
            GatewayError::NotFound(_)
            | GatewayError::NamespaceNotFound(_)
            | GatewayError::AuthenticationFailed(_),
        ) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => gateway_error_fallback(e),
    }
}

/// `name` with a field for each pair, as the S3 API answers.
fn xml_result(name: &str, fields: &[(&str, &str)]) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <{name} xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">"
    );
    for (field, value) in fields {
        xml.extend(["<", field, ">", &xml_text(value), "</", field, ">"]);
    }
    xml.extend(["</", name, ">"]);
    xml
}

/// Whether XML can say `c`.
pub(crate) fn xml_has(c: char) -> bool {
    !matches!(c, '\0'..'\t' | '\u{b}' | '\u{c}' | '\u{e}'..' ' | '\u{fffe}' | '\u{ffff}')
}

/// `text` as it stands in an element.
pub(crate) fn xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // A parser reads a bare one as a line feed or a space.
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c if !xml_has(c) => out.push(char::REPLACEMENT_CHARACTER),
            c => out.push(c),
        }
    }
    out
}

/// The most that a list of 10,000 parts can take, with checksums.
const MAX_PART_LIST: usize = 4 * 1024 * 1024;

/// What a client is told whose `CompleteMultipartUpload` is not taken.
fn malformed() -> crate::s3_body::Wrong {
    let why = "the list of parts cannot be read";
    (StatusCode::BAD_REQUEST, "MalformedXML", why.into())
}

/// The parts in the body of a `CompleteMultipartUpload`, or the S3 error for
/// it. `None` if there is no body: all parts then.
async fn listed_parts(
    headers: &HeaderMap,
    body: axum::body::Body,
    signed: SignedBody,
) -> Result<Option<Vec<ListedPart>>, crate::s3_body::Wrong> {
    // Ignored, it would replace what the client wants to keep.
    if has_condition(headers) {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "NotImplemented",
            "a condition on a multipart upload is not supported".into(),
        ));
    }
    let body = axum::body::to_bytes(body, MAX_PART_LIST).await;
    let body = body.map_err(|_| malformed())?;
    let body = crate::s3_body::object_bytes(headers, body, signed)?;
    if body.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(&body).map_err(|_| malformed())?;
    let parts = read_list(text)
        .filter(|p| !p.is_empty())
        .ok_or_else(malformed)?;
    if !parts.windows(2).all(|two| two[0].number < two[1].number) {
        return Err((
            StatusCode::BAD_REQUEST,
            "InvalidPartOrder",
            "the parts are not in the order of their numbers".into(),
        ));
    }
    Ok(Some(parts))
}

/// The `Part`s of a `CompleteMultipartUpload`, `None` if it is not one. In one
/// pass: anybody can send a list that a reader which keeps a tree of it, or
/// looks at its attributes, pays for with gigabytes or seconds.
fn read_list(text: &str) -> Option<Vec<ListedPart>> {
    use quick_xml::escape::resolve_predefined_entity;
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(text);
    let (mut depth, mut roots, mut in_part) = (0_usize, 0, false);
    let mut parts = Vec::new();
    // The number and the `ETag` of the part that is open, and which of the two
    // the text belongs to.
    let (mut fields, mut open) = ([String::new(), String::new()], None);
    loop {
        match reader.read_event().ok()? {
            Event::Start(tag) => {
                depth += 1;
                let name = tag.local_name();
                match (depth, name.as_ref()) {
                    (1, b"CompleteMultipartUpload") => roots += 1,
                    (1, _) => return None,
                    (2, name) => {
                        in_part = name == b"Part";
                        fields.iter_mut().for_each(String::clear);
                    }
                    (3, b"PartNumber") if in_part => open = Some(0),
                    (3, b"ETag") if in_part => open = Some(1),
                    _ => {}
                }
            }
            Event::End(_) => {
                depth -= 1;
                match depth {
                    2 => open = None,
                    1 if in_part => parts.push(ListedPart {
                        number: fields[0].trim().parse().ok()?,
                        etag: fields[1].trim().trim_matches('"').to_owned(),
                    }),
                    _ => {}
                }
            }
            // An element without content: a list, or a part, has some.
            Event::Empty(tag) => {
                if depth == 0 || (depth == 1 && tag.local_name().as_ref() == b"Part") {
                    return None;
                }
            }
            Event::Text(text) => {
                if let Some(open) = open.filter(|_| depth == 3) {
                    fields[open].push_str(&text.decode().ok()?);
                }
            }
            Event::CData(text) => {
                if let Some(open) = open.filter(|_| depth == 3) {
                    fields[open].push_str(&text.decode().ok()?);
                }
            }
            Event::GeneralRef(name) => {
                let one = name.resolve_char_ref().ok()?;
                let named = name.decode().ok()?;
                if let Some(open) = open.filter(|_| depth == 3) {
                    match one {
                        Some(c) => fields[open].push(c),
                        None => fields[open].push_str(resolve_predefined_entity(&named)?),
                    }
                }
            }
            Event::DocType(_) => return None,
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) => {}
            Event::Eof => return (depth == 0 && roots == 1).then_some(parts),
        }
    }
}

/// Query params for POST — distinguishes `CreateMultipartUpload` from `CompleteMultipartUpload`.
#[derive(serde::Deserialize, Default)]
struct PostParams {
    uploads: Option<String>,
    #[serde(rename = "uploadId")]
    upload_id: Option<String>,
}

async fn post_multipart<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    axum::extract::OriginalUri(original_uri): axum::extract::OriginalUri,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<PostParams>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> impl IntoResponse {
    let ns_id = namespace_from_bucket(&bucket);
    let request_scheme = request_scheme(&caller, &original_uri, &headers);
    let request_path_and_query = original_uri
        .path_and_query()
        .map_or_else(|| format!("/{bucket}/{key}"), |pq| pq.as_str().to_owned());

    let tenant_label = tenant_label(&caller);
    let peers = caller.redirects(&state.peers);

    let refused = |e| {
        let (shard_id, leader) = match e {
            GatewayError::LeaderUnavailable {
                shard_id,
                leader_hint,
            } => (shard_id, leader_hint),
            GatewayError::ForwardToLeader {
                shard_id,
                leader_node_id,
            } => (shard_id, Some(leader_node_id.0)),
            e => return gateway_error_fallback(e),
        };
        leader_unavailable_response(
            &axum::http::Method::POST,
            &request_scheme,
            &request_path_and_query,
            shard_id,
            leader,
            peers,
            state.stale_leader_redirects_total.as_deref(),
            &tenant_label,
        )
    };

    // POST ?uploads → CreateMultipartUpload
    if params.uploads.is_some() {
        let req = CreateMultipartUploadRequest {
            who: caller.who.clone(),
            namespace_id: ns_id,
            key: key.clone(),
        };
        return match state.gateway.create_multipart_upload(&req).await {
            Ok(resp) => (
                StatusCode::OK,
                [("content-type", "application/xml")],
                xml_result(
                    "InitiateMultipartUploadResult",
                    &[
                        ("Bucket", &bucket),
                        ("Key", &key),
                        ("UploadId", &resp.upload_id),
                    ],
                ),
            )
                .into_response(),
            Err(e) => refused(e),
        };
    }

    // POST ?uploadId=X → CompleteMultipartUpload. With another key than the
    // upload was started with there is no such upload.
    if let Some(upload_id) = params.upload_id {
        let parts = match listed_parts(&headers, body, caller.body()).await {
            Ok(parts) => parts,
            Err((status, code, why)) => return s3_error_response(status, code, &why),
        };
        if let Err(refusal) = state.access.still(&caller).await {
            return self::refused(&refusal);
        }
        let req = CompleteMultipartUploadRequest {
            who: caller.who.clone(),
            namespace_id: ns_id,
            upload_id,
            key: Some(key.clone()),
            parts,
        };
        return match state.gateway.complete_multipart_upload(&req).await {
            Ok(resp) => (
                StatusCode::OK,
                [
                    ("content-type", "application/xml".to_owned()),
                    ("etag", format!("\"{}\"", resp.etag)),
                ],
                xml_result(
                    "CompleteMultipartUploadResult",
                    &[
                        ("Location", &format!("/{bucket}/{key}")),
                        ("Bucket", &bucket),
                        ("Key", &key),
                        ("ETag", &format!("\"{}\"", resp.etag)),
                    ],
                ),
            )
                .into_response(),
            Err(GatewayError::InvalidArgument(msg)) => {
                s3_error_response(StatusCode::BAD_REQUEST, "InvalidPart", &msg)
            }
            Err(GatewayError::NotFound(why)) => no_such_upload(&why),
            Err(e) => refused(e),
        };
    }

    (StatusCode::BAD_REQUEST, "missing ?uploads or ?uploadId").into_response()
}

/// Query params for DELETE — distinguishes `DeleteObject` from `AbortMultipartUpload`.
#[derive(serde::Deserialize, Default)]
struct DeleteParams {
    #[serde(rename = "uploadId")]
    upload_id: Option<String>,
}

async fn delete_or_abort<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    axum::extract::OriginalUri(original_uri): axum::extract::OriginalUri,
    Path((bucket, key)): Path<(String, String)>,
    Query(params): Query<DeleteParams>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let ns_id = namespace_from_bucket(&bucket);
    let request_scheme = request_scheme(&caller, &original_uri, &headers);
    let request_path_and_query = original_uri
        .path_and_query()
        .map_or_else(|| format!("/{bucket}/{key}"), |pq| pq.as_str().to_owned());

    let method = axum::http::Method::DELETE;
    let tenant_label = tenant_label(&caller);
    let peers = caller.redirects(&state.peers);

    let refused = |e| match e {
        GatewayError::LeaderUnavailable {
            shard_id,
            leader_hint,
        } => leader_unavailable_response(
            &method,
            &request_scheme,
            &request_path_and_query,
            shard_id,
            leader_hint,
            peers,
            state.stale_leader_redirects_total.as_deref(),
            &tenant_label,
        ),
        GatewayError::ForwardToLeader {
            shard_id,
            leader_node_id,
        } => leader_unavailable_response(
            &method,
            &request_scheme,
            &request_path_and_query,
            shard_id,
            Some(leader_node_id.0),
            peers,
            state.stale_leader_redirects_total.as_deref(),
            &tenant_label,
        ),
        e => gateway_error_fallback(e),
    };

    // DELETE ?uploadId=X → AbortMultipartUpload
    if let Some(upload_id) = params.upload_id {
        let upload = AbortMultipartUploadRequest {
            who: caller.who.clone(),
            namespace_id: ns_id,
            key,
            upload_id,
        };
        return match state.gateway.abort_multipart_upload(&upload).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(GatewayError::NotFound(why)) => no_such_upload(&why),
            Err(e) => refused(e),
        };
    }

    // Ignored, it would delete what the client wants to keep.
    if has_condition(&headers) {
        return not_implemented("a condition on a DELETE is not supported");
    }

    // Regular DeleteObject. S3 DELETE is idempotent: a no-op on missing keys
    // returns 204. A key is a name, also if it looks like an id (ADR-059 D1).
    let deleted = state.gateway.delete_by_name(&caller.who, ns_id, &key).await;

    match deleted {
        // Another tenant's object is answered as one that is not there (I-T1).
        Ok(false)
        | Err(
            GatewayError::NotFound(_)
            | GatewayError::NamespaceNotFound(_)
            | GatewayError::AuthenticationFailed(_),
        ) => {
            not_there();
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refused(e),
    }
}

// ── Bucket-level handlers (S3 5.2) ──────────────────────────────────

/// `PUT /<bucket>` — create a bucket. Returns 200 or 409.
async fn create_bucket<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    axum::extract::OriginalUri(original_uri): axum::extract::OriginalUri,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    if s3_policy::is_asked(&original_uri) {
        let of = (bucket.as_str(), namespace_from_bucket(&bucket));
        return s3_policy::change(&state, &caller, of, Some((&headers, body))).await;
    }
    let request_scheme = request_scheme(&caller, &original_uri, &headers);
    let request_path_and_query = original_uri
        .path_and_query()
        .map_or_else(|| format!("/{bucket}"), |pq| pq.as_str().to_owned());

    let tenant_label = tenant_label(&caller);
    let peers = caller.redirects(&state.peers);

    if !is_bucket_name(&bucket) {
        let why = "The specified bucket is not valid.";
        return s3_error_response(StatusCode::BAD_REQUEST, "InvalidBucketName", why);
    }
    let ns_id = namespace_from_bucket(&bucket);
    if let Err(e) = state
        .gateway
        .make_namespace(&caller.who, ns_id, &bucket)
        .await
    {
        return match e {
            GatewayError::LeaderUnavailable {
                shard_id,
                leader_hint,
            } => leader_unavailable_response(
                &axum::http::Method::PUT,
                &request_scheme,
                &request_path_and_query,
                shard_id,
                leader_hint,
                peers,
                state.stale_leader_redirects_total.as_deref(),
                &tenant_label,
            ),
            GatewayError::ForwardToLeader {
                shard_id,
                leader_node_id,
            } => leader_unavailable_response(
                &axum::http::Method::PUT,
                &request_scheme,
                &request_path_and_query,
                shard_id,
                Some(leader_node_id.0),
                peers,
                state.stale_leader_redirects_total.as_deref(),
                &tenant_label,
            ),
            // Somebody has the name. Names that all tenants share cannot hide that.
            // Whoever may know of the bucket is told whose it is: they may be trying
            // again because they lost the answer.
            GatewayError::PreconditionFailed(_) => {
                let own = state.gateway.see_namespace(&caller.who, ns_id).await;
                let (code, why) = if own.is_ok() {
                    let why = "Your tenant has this bucket already.";
                    ("BucketAlreadyOwnedByYou", why)
                } else {
                    let why = "The requested bucket name is not available.";
                    ("BucketAlreadyExists", why)
                };
                s3_error_response(StatusCode::CONFLICT, code, why)
            }
            other => gateway_error_fallback(other),
        };
    }

    StatusCode::OK.into_response()
}

/// AWS's rules for a new bucket's name, and no UUID: the control plane takes that for a
/// namespace's id, so the admin could not say which rights the bucket has. One that exists
/// under another name is served.
#[must_use]
pub fn is_bucket_name(name: &str) -> bool {
    let plain = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let bytes = name.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes.iter().all(|c| plain(*c) || matches!(c, b'-' | b'.'))
        && [bytes.first(), bytes.last()]
            .into_iter()
            .flatten()
            .all(|c| plain(*c))
        && !name.contains("..")
        && uuid::Uuid::parse_str(name).is_err()
}

/// `DELETE /<bucket>`: whoever may is told that it is not built.
async fn delete_bucket<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    uri: axum::http::Uri,
    Path(bucket): Path<String>,
) -> axum::response::Response {
    let namespace = namespace_from_bucket(&bucket);
    if s3_policy::is_asked(&uri) {
        return s3_policy::change(&state, &caller, (&bucket, namespace), None).await;
    }
    let removed = state.gateway.remove_namespace(&caller.who, namespace);
    match removed.await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => gateway_error_fallback(e),
    }
}

/// `HEAD /<bucket>`: 200, 403 if the requester may not know more of it, or 404 if their
/// tenant has none.
async fn head_bucket<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    Path(bucket): Path<String>,
) -> axum::response::Response {
    let namespace = namespace_from_bucket(&bucket);
    match state.gateway.see_namespace(&caller.who, namespace).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => gateway_error_fallback(e),
    }
}

/// `GET /` — list all buckets. Returns XML `<ListAllMyBucketsResult>`.
async fn list_buckets<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
) -> axum::response::Response {
    let names = match state.gateway.namespace_names(&caller.who).await {
        Ok(names) => names,
        Err(e) => return gateway_error_fallback(e),
    };
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <ListAllMyBucketsResult>\
         <Buckets>",
    );
    for name in &names {
        xml.push_str("<Bucket><Name>");
        xml.push_str(&xml_text(name));
        xml.push_str("</Name></Bucket>");
    }
    xml.push_str("</Buckets></ListAllMyBucketsResult>");

    xml_response(xml)
}

async fn list_objects<G: GatewayOps + Send + Sync + 'static>(
    State(state): State<Arc<S3State<G>>>,
    Extension(caller): Extension<Caller>,
    uri: axum::http::Uri,
    Path(bucket): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    if s3_policy::is_asked(&uri) {
        let of = (bucket.as_str(), namespace_from_bucket(&bucket));
        return s3_policy::get(&state, &caller, of).await;
    }
    // Without a location it is the region that clients assume. Without a status there
    // never were versions.
    let of_the_bucket = [
        ("location", "LocationConstraint"),
        ("versioning", "VersioningConfiguration"),
    ];
    let of_the_bucket = of_the_bucket
        .iter()
        .find(|(asked, _)| query.contains_key(*asked));
    if let Some((_, answer)) = of_the_bucket {
        let namespace = namespace_from_bucket(&bucket);
        return match state.gateway.see_namespace(&caller.who, namespace).await {
            Ok(()) => xml_response(xml_result(answer, &[])),
            Err(e) => gateway_error_fallback(e),
        };
    }
    let listing = match crate::s3_list::Listing::new(&bucket, query) {
        Ok(listing) => listing,
        Err(why) => return s3_error_response(StatusCode::BAD_REQUEST, "InvalidArgument", &why),
    };
    let prefix = Some(listing.prefix.as_str()).filter(|p| !p.is_empty());
    let namespace = namespace_from_bucket(&bucket);
    let gateway = &state.gateway;
    let listed = gateway.list_objects(&caller.who, namespace, prefix);
    match listed.await {
        Ok(objects) => match listing.answer(objects) {
            Ok(xml) => xml_response(xml),
            Err(why) => s3_error_response(StatusCode::BAD_REQUEST, "InvalidRequest", &why),
        },
        Err(e) => gateway_error_fallback(e),
    }
}

fn xml_response(xml: String) -> axum::response::Response {
    (StatusCode::OK, [("content-type", "application/xml")], xml).into_response()
}

/// Map S3 bucket name to a deterministic `NamespaceId`.
#[must_use]
pub fn namespace_from_bucket(bucket: &str) -> NamespaceId {
    NamespaceId(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_DNS,
        bucket.as_bytes(),
    ))
}

/// How long a client may take for its TLS handshake, and for the head of each
/// request. Anybody can connect, so neither may last for ever.
const HANDSHAKE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
const HEAD_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Start the S3 HTTP server with optional mTLS.
///
/// With a `tls_config` a client may present a tenant's certificate and need
/// not: a signature does as well (ADR-058). Without one it serves plaintext
/// (development only).
#[allow(clippy::expect_used, clippy::missing_panics_doc)]
pub async fn run_s3_server(
    addr: SocketAddr,
    router: Router,
    tls_config: Option<std::sync::Arc<rustls::ServerConfig>>,
) {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("S3 bind failed");

    if let Some(tls) = tls_config {
        let acceptor = tokio_rustls::TlsAcceptor::from(tls);
        tracing::info!(addr = %addr, "S3 HTTP gateway listening (mTLS)");

        loop {
            let (tcp_stream, from) = match listener.accept().await {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = %e, "S3 accept error");
                    continue;
                }
            };
            let acceptor = acceptor.clone();
            let router = router.clone();
            tokio::spawn(async move {
                let Ok(greeted) =
                    tokio::time::timeout(HANDSHAKE_WAIT, acceptor.accept(tcp_stream)).await
                else {
                    tracing::debug!("S3: a client did not finish its TLS handshake");
                    return;
                };
                match greeted {
                    Ok(tls_stream) => {
                        // Of this connection, so nothing a client sends says it.
                        let certs = tls_stream.get_ref().1.peer_certificates();
                        let cert = certs.and_then(|chain| chain.first());
                        let peer = PeerTenant::of(cert.map(AsRef::as_ref));
                        let source = Source::of(from.ip());
                        let router = router.layer(Extension(peer)).layer(Extension(source));
                        let io = hyper_util::rt::TokioIo::new(tls_stream);
                        let svc =
                            hyper_util::service::TowerToHyperService::new(router.into_service());
                        // HTTP/1.1 only: the listener offers no other, and
                        // looking for HTTP/2 would wait for ever.
                        let mut http = hyper::server::conn::http1::Builder::new();
                        http.timer(hyper_util::rt::TokioTimer::new())
                            .header_read_timeout(HEAD_WAIT);
                        if let Err(e) = http.serve_connection(io, svc).await {
                            tracing::debug!(error = %e, "S3 connection error");
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "S3 TLS handshake failed");
                    }
                }
            });
        }
    }
    tracing::warn!(addr = %addr, "S3 HTTP gateway listening (PLAINTEXT — development only)");
    axum::serve(listener, router).await.ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::mem_gateway::InMemoryGateway;
    use crate::s3::S3Gateway;
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_crypto::keys::SystemMasterKey;

    fn test_router() -> Router {
        let master_key = SystemMasterKey::new([0u8; 32], KeyEpoch(1));
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            master_key,
        );
        let s3gw = S3Gateway::new(gw);
        let tenant = OrgId(uuid::Uuid::nil());
        s3_router(s3gw, tenant)
    }

    /// A name that a directory has cannot be an object's (I-V2, step A2).
    #[tokio::test]
    async fn an_object_does_not_take_a_directorys_name() {
        let refused = GatewayError::AlreadyExists("d".into());
        let answer = gateway_error_fallback(refused);
        assert_eq!(answer.status(), axum::http::StatusCode::CONFLICT);
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("ObjectExistsAsDirectory"), "{body}");
    }

    /// A gateway that records which floors it was asked for and answers them
    /// as told. It has no objects, and takes every write.
    #[derive(Default)]
    struct FloorSpy {
        behind: std::sync::atomic::AtomicBool,
        floors: std::sync::Mutex<Vec<NamespaceId>>,
        observed: std::sync::Mutex<Vec<kiseki_log::intent::PerspectiveSeq>>,
    }

    #[async_trait::async_trait]
    impl GatewayOps for FloorSpy {
        async fn read(
            &self,
            _: crate::ops::ReadRequest,
        ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
            Err(GatewayError::NotFound("no object".into()))
        }
        async fn write(
            &self,
            req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            Ok(crate::ops::WriteResponse {
                composition_id: kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(5)),
                bytes_written: req.data.len() as u64,
            })
        }
        async fn delete_by_name(
            &self,
            _who: &kiseki_common::rights::Requester,
            _: NamespaceId,
            _: &str,
        ) -> Result<bool, crate::error::GatewayError> {
            Ok(true)
        }
        fn observe_perspective(
            &self,
            seq: kiseki_log::intent::PerspectiveSeq,
        ) -> Result<(), crate::error::GatewayError> {
            self.observed.lock().unwrap().push(seq);
            Ok(())
        }
        async fn presented_read_floor(
            &self,
            namespace_id: NamespaceId,
        ) -> Result<(), crate::error::GatewayError> {
            self.floors.lock().unwrap().push(namespace_id);
            if self.behind.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(GatewayError::ServiceUnavailable("behind".into()));
            }
            Ok(())
        }
        fn perspective_now(&self) -> Option<kiseki_log::intent::PerspectiveSeq> {
            "9.8.7".parse().ok()
        }
    }

    /// The answer to `method uri`, presenting `token`, and the floors asked.
    async fn presenting(
        spy: &Arc<FloorSpy>,
        method: &str,
        uri: &str,
        token: Option<&str>,
    ) -> (StatusCode, Option<String>, Vec<NamespaceId>) {
        spy.floors.lock().unwrap().clear();
        let app = s3_router(S3Gateway::new(Arc::clone(spy)), OrgId(uuid::Uuid::nil()));
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            req = req.header(PERSPECTIVE_HEADER, token);
        }
        let resp = app.oneshot(req.body(Body::from("x")).unwrap()).await;
        let resp = resp.unwrap();
        let given = resp.headers().get(PERSPECTIVE_HEADER);
        let given = given.map(|v| v.to_str().unwrap().to_owned());
        let floors = spy.floors.lock().unwrap().clone();
        (resp.status(), given, floors)
    }

    /// I-V5: every read that presents a token is refused while the floor of
    /// its bucket is not met, however the bucket is spelled. Without a token
    /// no floor is asked for.
    #[tokio::test]
    async fn a_presented_token_puts_every_read_behind_the_floor() {
        let spy = Arc::new(FloorSpy::default());
        spy.behind.store(true, std::sync::atomic::Ordering::SeqCst);
        let ns = namespace_from_bucket("photos");
        for (method, uri) in [
            ("GET", "/photos/a/b"),
            ("GET", "/%70hotos/a/b"),
            ("HEAD", "/photos/a/b"),
            ("DELETE", "/photos/a/b"),
            ("GET", "/photos"),
            ("GET", "/photos?list-type=2&prefix=a"),
            ("HEAD", "/photos"),
        ] {
            let (status, given, floors) = presenting(&spy, method, uri, Some("1.2.3")).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
            assert_eq!((given, floors), (None, vec![ns]), "{method} {uri}");
            let (status, _, floors) = presenting(&spy, method, uri, None).await;
            assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}");
            assert!(floors.is_empty(), "{method} {uri}");
        }
        spy.behind.store(false, std::sync::atomic::Ordering::SeqCst);
        let (status, _, floors) = presenting(&spy, "GET", "/photos/a", Some("1.2.3")).await;
        assert_eq!((status, floors), (StatusCode::NOT_FOUND, vec![ns]));
    }

    /// I-V5: a token this service did not give is refused, never ignored.
    #[tokio::test]
    async fn a_malformed_token_is_refused() {
        let spy = Arc::new(FloorSpy::default());
        for method in ["GET", "HEAD", "PUT", "DELETE"] {
            for token in ["", "7", "1.2.3.4", "now"] {
                let (status, ..) = presenting(&spy, method, "/photos/a", Some(token)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {token:?}");
            }
        }
    }

    /// I-V5: an acknowledged write answers with a token, a refused one and a
    /// read do not.
    #[tokio::test]
    async fn an_acknowledged_write_answers_with_a_token() {
        let spy = Arc::new(FloorSpy::default());
        for method in ["PUT", "DELETE"] {
            let (status, given, _) = presenting(&spy, method, "/photos/a", None).await;
            assert!(status.is_success(), "{method}: {status}");
            assert_eq!(given.as_deref(), Some("9.8.7"), "{method}");
        }
        for (method, uri) in [
            ("GET", "/photos/a"),
            ("PUT", "/photos/a?uploadId=u&partNumber=1"),
        ] {
            let (status, given, _) = presenting(&spy, method, uri, None).await;
            assert!(!status.is_success(), "{method}: {status}");
            assert_eq!(given, None, "{method}");
        }
        let (status, given, _) = presenting(&spy, "GET", "/photos", None).await;
        assert_eq!((status, given), (StatusCode::OK, None));
    }

    /// I-V5: a write that presents a token is ordered after it; a read
    /// orders nothing.
    #[tokio::test]
    async fn a_write_is_ordered_after_the_token_it_presents() {
        let spy = Arc::new(FloorSpy::default());
        for method in ["PUT", "DELETE", "GET", "HEAD"] {
            presenting(&spy, method, "/photos/a", Some("1.2.3")).await;
        }
        let token = "1.2.3".parse().unwrap();
        assert_eq!(*spy.observed.lock().unwrap(), [token, token]);
    }

    /// Clause (R): an object whose data cannot be read is not absent, though
    /// the reason says "not found" too.
    #[tokio::test]
    async fn an_unreadable_object_is_not_answered_as_absent() {
        struct Broken;
        #[async_trait::async_trait]
        impl GatewayOps for Broken {
            async fn read(
                &self,
                _: crate::ops::ReadRequest,
            ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
                Err(GatewayError::Upstream("chunk not found".into()))
            }
            async fn write(
                &self,
                _: crate::ops::WriteRequest,
            ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
                unreachable!()
            }
            async fn delete_by_name(
                &self,
                _who: &kiseki_common::rights::Requester,
                _: NamespaceId,
                _: &str,
            ) -> Result<bool, crate::error::GatewayError> {
                Err(GatewayError::Upstream("chunk not found".into()))
            }
            async fn lookup_object_by_name(
                &self,
                _who: &kiseki_common::rights::Requester,
                _: NamespaceId,
                _: &str,
            ) -> Result<Option<CompositionId>, crate::error::GatewayError> {
                Ok(Some(CompositionId(uuid::Uuid::from_u128(5))))
            }
        }
        let app = s3_router(S3Gateway::new(Broken), OrgId(uuid::Uuid::nil()));
        for method in ["GET", "HEAD", "DELETE"] {
            let req = Request::builder().method(method).uri("/photos/a");
            let resp = app.clone().oneshot(req.body(Body::empty()).unwrap()).await;
            let status = resp.unwrap().status();
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{method}");
        }
    }

    /// Bug 12 (GCP 2026-05-04 3rd run): PUT object to a bucket that
    /// hasn't been registered first via `PUT /<bucket>` previously
    /// returned 500 with body
    /// `"upstream error: namespace not found: NamespaceId(...)"` —
    /// operationally opaque, looks like a server failure when it's
    /// actually operator error. The contract is now: a typed
    /// `GatewayError::NamespaceNotFound` from the gateway maps to S3
    /// 404 with body `NoSuchBucket`.
    #[tokio::test(flavor = "multi_thread")]
    async fn put_to_unregistered_bucket_returns_404_no_such_bucket() {
        let app = test_router();

        // PUT object to a bucket that was never created via PUT /bucket.
        let req = Request::builder()
            .method("PUT")
            .uri("/absent-bucket/some-key")
            .body(Body::from(&b"payload"[..]))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "PUT to unregistered bucket must return 404, not 500",
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body_bytes);
        assert!(
            body.contains("NoSuchBucket"),
            "response body must carry the standard S3 NoSuchBucket code; got: {body}",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_bucket_returns_200() {
        let app = test_router();
        let req = Request::builder()
            .method("PUT")
            .uri("/test-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn duplicate_bucket_returns_409() {
        let app = test_router();

        // First create.
        let req = Request::builder()
            .method("PUT")
            .uri("/dup-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Second create — should conflict.
        let req = Request::builder()
            .method("PUT")
            .uri("/dup-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn head_nonexistent_bucket_returns_404() {
        let app = test_router();
        let req = Request::builder()
            .method("HEAD")
            .uri("/no-such-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn head_existing_bucket_returns_200() {
        let app = test_router();

        // Create bucket first.
        let req = Request::builder()
            .method("PUT")
            .uri("/my-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // HEAD should find it.
        let req = Request::builder()
            .method("HEAD")
            .uri("/my-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_bucket_has_a_name_as_aws_has_them() {
        let app = test_router();
        let long = |n| "a".repeat(n);
        let status = |name: String| {
            let req = Request::put(format!("/{name}"))
                .body(Body::empty())
                .unwrap();
            let answer = app.clone().oneshot(req);
            async move { answer.await.unwrap().status() }
        };
        for good in ["abc", "2026.runs-a", &long(63)] {
            assert_eq!(status(good.to_owned()).await, StatusCode::OK, "{good}");
        }
        for bad in [
            "ab",
            &long(64),
            "Runs",
            "my_runs",
            "-ab",
            "ab.",
            "a..b",
            "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            "a%20b",
        ] {
            let told = status(bad.to_owned()).await;
            assert_eq!(told, StatusCode::BAD_REQUEST, "{bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bucket_is_not_said_to_be_removed() {
        let app = test_router();

        let req = Request::builder()
            .method("PUT")
            .uri("/del-bucket")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        let req = Request::builder()
            .method("DELETE")
            .uri("/del-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        // It is still there.
        let head = Request::head("/del-bucket").body(Body::empty()).unwrap();
        let head = app.clone().oneshot(head).await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_nonexistent_bucket_returns_404() {
        let app = test_router();
        let req = Request::builder()
            .method("DELETE")
            .uri("/ghost-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_buckets_returns_xml() {
        let app = test_router();

        // Create two buckets.
        let req = Request::builder()
            .method("PUT")
            .uri("/alpha")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        let req = Request::builder()
            .method("PUT")
            .uri("/beta")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        // List.
        let req = Request::builder()
            .method("GET")
            .uri("/")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("<Name>alpha</Name>"), "xml: {xml}");
        assert!(xml.contains("<Name>beta</Name>"), "xml: {xml}");
        assert!(xml.contains("ListAllMyBucketsResult"), "xml: {xml}");
    }

    // ---------- S3 PutObject — empty body creates zero-byte object ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn put_empty_body_returns_200_with_etag() {
        let app = test_router();

        // Create bucket first.
        let req = Request::builder()
            .method("PUT")
            .uri("/empty-bucket")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        // PUT with empty body.
        let req = Request::builder()
            .method("PUT")
            .uri("/empty-bucket/empty-key")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get("etag").is_some(),
            "ETag should be returned for empty body PUT"
        );
    }

    /// AWS's answer to a key over its limit, with this server's limit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_is_too_long_is_refused() {
        let app = test_router();
        let send = |method: &str, path: String| {
            let req = Request::builder().method(method).uri(path);
            app.clone().oneshot(req.body(Body::from("data")).unwrap())
        };
        send("PUT", "/keys".into()).await.unwrap();
        let key = "k".repeat(crate::ops::MAX_PATH_BYTES);
        let fits = send("PUT", format!("/keys/{key}")).await.unwrap();
        assert_eq!(fits.status(), StatusCode::OK);
        for (method, query) in [("PUT", ""), ("POST", "?uploads")] {
            let refused = send(method, format!("/keys/{key}k{query}")).await.unwrap();
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            let body = refused.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&body).into_owned();
            assert!(body.contains("<Code>KeyTooLongError</Code>"), "{body}");
        }
    }

    // ---------- S3 GetObject — nonexistent returns 404 ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn get_nonexistent_object_returns_404() {
        let app = test_router();
        let req = Request::builder()
            .method("GET")
            .uri("/default/00000000-0000-0000-0000-000000000099")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// Pin the `kiseki_gateway_request_duration_seconds` wiring.
    /// The metric is registered in `kiseki-server::metrics`, but
    /// before this commit it had no observation site — `/metrics`
    /// always emitted zero counts and the GCP perf clusters had
    /// no read-path latency signal. Confirm a request through the
    /// router increments the histogram count for the matching
    /// method label.
    #[tokio::test(flavor = "multi_thread")]
    async fn request_duration_histogram_is_observed() {
        use prometheus::{HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry};

        let registry = Registry::new();
        let counter = Arc::new(
            IntCounterVec::new(
                Opts::new("kiseki_gateway_requests_total_test", "test"),
                &["method", "status"],
            )
            .unwrap(),
        );
        registry.register(Box::new((*counter).clone())).unwrap();
        let histogram = Arc::new(
            HistogramVec::new(
                HistogramOpts::new("kiseki_gateway_request_duration_seconds_test", "test")
                    .buckets(vec![0.001, 0.01, 0.1, 1.0]),
                &["method"],
            )
            .unwrap(),
        );
        registry.register(Box::new((*histogram).clone())).unwrap();

        let master_key = SystemMasterKey::new([0u8; 32], KeyEpoch(1));
        let gw = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            master_key,
        );
        let s3gw = S3Gateway::new(gw);
        let tenant = OrgId(uuid::Uuid::nil());
        let app = s3_router_with_peers(
            s3gw,
            S3Access::Everybody(tenant),
            None,
            Some(Arc::clone(&counter)),
            Some(Arc::clone(&histogram)),
            HashMap::new(),
            None,
        );

        // Any request — a GET on a missing bucket — must move the
        // GET histogram count above zero.
        let req = Request::builder()
            .method("GET")
            .uri("/no-such-bucket/00000000-0000-0000-0000-000000000099")
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();

        let get_count = histogram.with_label_values(&["GET"]).get_sample_count();
        assert!(
            get_count >= 1,
            "kiseki_gateway_request_duration_seconds{{method=GET}} \
             must observe at least one sample after a GET request \
             (got {get_count}); without this wiring the histogram \
             stays at zero forever",
        );
    }

    // ---------- S3 GetObject — invalid UUID key returns 404 ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn get_invalid_uuid_returns_404() {
        let app = test_router();
        let req = Request::builder()
            .method("GET")
            .uri("/default/not-a-uuid")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ---------- S3 HeadObject — metadata without body ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn head_object_returns_content_length_and_empty_body() {
        let app = test_router();

        // Create bucket.
        let req = Request::builder()
            .method("PUT")
            .uri("/head-bucket")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        // PUT 100-byte object.
        let data = vec![0x42u8; 100];
        let req = Request::builder()
            .method("PUT")
            .uri("/head-bucket/some-key")
            .body(Body::from(data))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder()
            .method("HEAD")
            .uri("/head-bucket/some-key")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cl = resp
            .headers()
            .get("content-length")
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(cl, "100", "Content-Length should equal 100");

        // HEAD should have empty body.
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(body.is_empty(), "HEAD response body should be empty");
    }

    // ---------- S3 HeadObject — nonexistent returns 404 ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn head_nonexistent_object_returns_404() {
        let app = test_router();
        let req = Request::builder()
            .method("HEAD")
            .uri("/default/00000000-0000-0000-0000-000000000099")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ---------- S3 DeleteObject — returns 204 ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_object_returns_204() {
        let app = test_router();
        let req = Request::builder()
            .method("DELETE")
            .uri("/default/anything")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    // ---------- S3 ListObjectsV2 — prefix filtering ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn list_objects_prefix_filtering() {
        let app = test_router();

        // Create bucket + register namespace.
        let req = Request::builder()
            .method("PUT")
            .uri("/prefix-bucket")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        let req = Request::builder()
            .method("PUT")
            .uri("/prefix-bucket/obj1")
            .body(Body::from("data1"))
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        let req = Request::builder()
            .method("PUT")
            .uri("/prefix-bucket/obj2")
            .body(Body::from("data2"))
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        // List all objects (no prefix filter).
        let req = Request::builder()
            .method("GET")
            .uri("/prefix-bucket?list-type=2")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let xml = String::from_utf8(body.to_vec()).unwrap();
        let count: u64 = field(&xml, "KeyCount").parse().unwrap();
        assert_eq!(count, 2, "should have 2 objects");

        // List with a prefix that matches nothing.
        let req = Request::builder()
            .method("GET")
            .uri("/prefix-bucket?list-type=2&prefix=zzz")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let xml = String::from_utf8(body.to_vec()).unwrap();
        let count: u64 = field(&xml, "KeyCount").parse().unwrap();
        assert_eq!(count, 0, "prefix=zzz should match nothing");
    }

    // ---------- S3 ListObjectsV2 — pagination with max-keys ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn list_objects_pagination() {
        let app = test_router();

        // Create bucket.
        let req = Request::builder()
            .method("PUT")
            .uri("/page-bucket")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap();

        // PUT several objects.
        for i in 0..5 {
            let req = Request::builder()
                .method("PUT")
                .uri(format!("/page-bucket/obj-{i}"))
                .body(Body::from(format!("data-{i}")))
                .unwrap();
            app.clone().oneshot(req).await.unwrap();
        }

        // List with max-keys=2.
        let req = Request::builder()
            .method("GET")
            .uri("/page-bucket?list-type=2&max-keys=2")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let xml = String::from_utf8(body.to_vec()).unwrap();
        let count: u64 = field(&xml, "KeyCount").parse().unwrap();
        assert_eq!(count, 2, "should return max-keys=2 objects");
        assert_eq!(field(&xml, "IsTruncated"), "true");
        // The next page starts where this one ended.
        let next = field(&xml, "NextContinuationToken");
        let uri = format!("/page-bucket?list-type=2&max-keys=2&continuation-token={next}");
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(field(std::str::from_utf8(&body).unwrap(), "Key"), "obj-2");
    }

    // ---------- Original roundtrip test ----------

    #[tokio::test(flavor = "multi_thread")]
    async fn put_get_object_roundtrip() {
        let app = test_router();

        // Create bucket first (registers namespace).
        let req = Request::builder()
            .method("PUT")
            .uri("/roundtrip-bucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // PUT object.
        let req = Request::builder()
            .method("PUT")
            .uri("/roundtrip-bucket/any-key")
            .body(Body::from("hello world"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder()
            .method("GET")
            .uri("/roundtrip-bucket/any-key")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hello world");
    }

    /// Auditor finding A1 — verify the halt-mode path produces 503
    /// + Retry-After at the HTTP boundary (the gateway-side
    /// `ServiceUnavailable` mapping is tested in
    /// `mem_gateway::halt_mode_tests`).
    #[tokio::test(flavor = "multi_thread")]
    async fn get_object_returns_503_when_hydrator_halted() {
        use kiseki_composition::persistent::{CompositionStorage, HydrationBatch, MemoryStorage};

        // Build a CompositionStore whose backend reports halted=true.
        let storage = MemoryStorage::new();
        storage
            .apply_hydration_batch(HydrationBatch {
                shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
                puts: Vec::new(),
                removes: Vec::new(),
                owned: Vec::new(),
                name_ops: Vec::new(),
                namespaces: Vec::new(),
                new_last_applied_seq: kiseki_common::ids::SequenceNumber(0),
                stuck_state: Some(None),
                halted: Some(true),
                migrated_chunk_evictions: Vec::new(),
                gone: kiseki_composition::rights::JudgedBy::default(),
                as_files: Vec::new(),
            })
            .unwrap();
        let comp_store = CompositionStore::with_storage(Box::new(storage));

        let master_key = SystemMasterKey::new([0u8; 32], KeyEpoch(1));
        let gw = InMemoryGateway::new(
            comp_store,
            kiseki_chunk::arc_async(ChunkStore::new()),
            master_key,
        );
        let s3gw = S3Gateway::new(gw);
        let tenant = OrgId(uuid::Uuid::nil());
        let app = s3_router(s3gw, tenant);

        // The object may exist: this node does not know.
        let req = Request::builder()
            .method("GET")
            .uri("/halted-bucket/k")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        // Retry-After header must be present so load balancers /
        // SDK clients treat this as "try elsewhere."
        assert!(
            resp.headers().contains_key(axum::http::header::RETRY_AFTER),
            "503 must include Retry-After header",
        );
    }

    // === ADR-008 rev 2 / ADR-014 — S3 307 on LeaderUnavailable ===

    /// A write is sent to where its shard's leader is now.
    #[test]
    fn a_redirect_goes_to_where_the_node_is_now() {
        use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses};
        let at = |s3: &str| NodeAddresses {
            s3: Some(s3.to_owned()),
            ..NodeAddresses::default()
        };
        let nodes = ClusterNodes::new([(1, at("n1:9000"))].into());
        let peers = S3Peers::Live(nodes.clone());
        assert_eq!(
            (peers.addr_of(1), peers.addr_of(4)),
            (Some("n1:9000".into()), None)
        );
        nodes.replace([(1, at("n1:9001")), (4, at("n4:9000"))].into());
        assert_eq!(peers.addr_of(1), Some("n1:9001".into()));
        assert_eq!(peers.addr_of(4), Some("n4:9000".into()));
    }

    fn build_peer_map() -> S3Peers {
        let mut m = std::collections::HashMap::new();
        m.insert(1, "10.0.0.1:9000".to_owned());
        m.insert(2, "10.0.0.2:9000".to_owned());
        m.insert(3, "10.0.0.3:9000".to_owned());
        m.into()
    }

    /// PUT against `LeaderUnavailable{leader_hint=Some(2)}` MUST emit
    /// 307 Temporary Redirect with `Location: http://10.0.0.2:9000/...`.
    /// Finding S3 — scheme is the request's scheme (http here).
    #[tokio::test(flavor = "multi_thread")]
    async fn leader_unavailable_put_emits_307_with_peer_location() {
        let resp = leader_unavailable_response(
            &axum::http::Method::PUT,
            "http",
            "/mybucket/mykey?uploadId=abc",
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            Some(2),
            Some(&build_peer_map()),
            None,
            "unauthenticated",
        );
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        let loc = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .expect("Location header on 307")
            .to_str()
            .unwrap();
        assert_eq!(loc, "http://10.0.0.2:9000/mybucket/mykey?uploadId=abc");
        // Finding S5 — Retry-After header NOT emitted on 307 (sub-second
        // jitter isn't RFC-compliant; client-side backoff carries it).
        assert!(
            !resp.headers().contains_key(axum::http::header::RETRY_AFTER),
            "Retry-After must NOT be emitted on 307 (RFC 9110 §10.2.3 delta-seconds only)"
        );
    }

    /// Finding S3 — TLS deploys MUST get https:// redirects.
    #[tokio::test(flavor = "multi_thread")]
    async fn leader_unavailable_put_preserves_https_scheme() {
        let resp = leader_unavailable_response(
            &axum::http::Method::PUT,
            "https",
            "/mybucket/mykey",
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            Some(2),
            Some(&build_peer_map()),
            None,
            "unauthenticated",
        );
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        let loc = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            loc.starts_with("https://"),
            "HTTPS request must produce HTTPS redirect, got: {loc}"
        );
    }

    /// ADR-058 D3: "TLS" is this connection's, never what a header says.
    #[tokio::test]
    async fn a_redirect_of_a_tls_connection_stays_tls() {
        let access = S3Access::Judged(Arc::new(crate::s3_auth::AccessKeyStore::new()));
        let open = S3Access::Everybody(OrgId(uuid::Uuid::nil()));
        let tenant = Some((OrgId(uuid::Uuid::nil()), u64::MAX));
        let (method, uri) = (axum::http::Method::PUT, "/b/k".parse().unwrap());
        for said in ["http", "https"] {
            let headers = HeaderMap::from_iter([(
                axum::http::HeaderName::from_static("x-forwarded-proto"),
                said.parse().unwrap(),
            )]);
            let head = (&method, &uri, &headers);
            let caller = access.caller(head, Some(PeerTenant(tenant)), 0).await;
            assert_eq!(request_scheme(&caller.unwrap(), &uri, &headers), "https");
            let caller = open.caller(head, None, 0).await.unwrap();
            assert_eq!(request_scheme(&caller, &uri, &headers), said);
        }
    }

    /// Anybody can send any word as a method, and a metric forgets none.
    #[tokio::test]
    async fn an_unknown_method_gets_no_metric_of_its_own() {
        let opts = prometheus::Opts::new("requests_by_method_test", "test");
        let counter = prometheus::IntCounterVec::new(opts, &["method", "status"]).unwrap();
        let counter = Arc::new(counter);
        let gateway = InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0u8; 32], KeyEpoch(1)),
        );
        let access = S3Access::Judged(Arc::new(crate::s3_auth::AccessKeyStore::new()));
        let metric = Some(Arc::clone(&counter));
        let gateway = S3Gateway::new(gateway);
        let app = s3_router_with_peers(gateway, access, None, metric, None, HashMap::new(), None);
        for method in ["AAAA1", "AAAA2", "get", "PUT"] {
            let request = Request::builder().method(method).uri("/b/k");
            let request = request.body(Body::empty()).unwrap();
            let answer = app.clone().oneshot(request).await.unwrap();
            assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        }
        let count = |method| counter.with_label_values(&[method, "403"]).get();
        assert_eq!((count("other"), count("PUT")), (3, 1));
        let kept = prometheus::core::Collector::collect(&*counter);
        assert_eq!(kept[0].get_metric().len(), 2);
    }

    /// Finding S6 — GET against `LeaderUnavailable` MUST NOT 307;
    /// reads are served by any node with composition state (ADR-040
    /// §D6.3). The error maps to 503 + Retry-After (matching the
    /// existing `ServiceUnavailable` path).
    #[tokio::test(flavor = "multi_thread")]
    async fn leader_unavailable_get_returns_503_not_307() {
        let resp = leader_unavailable_response(
            &axum::http::Method::GET,
            "http",
            "/mybucket/mykey",
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            Some(2),
            Some(&build_peer_map()),
            None,
            "unauthenticated",
        );
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "GET against LeaderUnavailable must be 503, not 307"
        );
        assert!(
            resp.headers().contains_key(axum::http::header::RETRY_AFTER),
            "503 must carry Retry-After"
        );
    }

    /// `LeaderUnavailable` with NO leader hint (active election) MUST
    /// fall back to 503 + Retry-After — no peer to redirect to.
    #[tokio::test(flavor = "multi_thread")]
    async fn leader_unavailable_without_hint_falls_back_to_503() {
        let resp = leader_unavailable_response(
            &axum::http::Method::PUT,
            "http",
            "/mybucket/mykey",
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            None, // no leader hint — mid-election
            Some(&build_peer_map()),
            None,
            "unauthenticated",
        );
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            resp.headers().contains_key(axum::http::header::RETRY_AFTER),
            "503 fallback must carry Retry-After"
        );
    }

    /// `LeaderUnavailable` with a hint that's NOT in the peer map (e.g.
    /// a node that's no longer in the cluster) MUST fall back to 503.
    #[tokio::test(flavor = "multi_thread")]
    async fn leader_unavailable_with_unknown_peer_falls_back_to_503() {
        let resp = leader_unavailable_response(
            &axum::http::Method::PUT,
            "http",
            "/mybucket/mykey",
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            Some(99), // not in peer map
            Some(&build_peer_map()),
            None,
            "unauthenticated",
        );
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Finding S8 — the metric counter is bumped on every 307 emission
    /// with `protocol="s3"`.
    #[tokio::test(flavor = "multi_thread")]
    async fn leader_unavailable_bumps_stale_leader_redirects_counter() {
        let counter = std::sync::Arc::new(
            prometheus::IntCounterVec::new(
                prometheus::Opts::new(
                    "test_stale_leader_redirects_total",
                    "test counter for unit test",
                ),
                &["protocol", "tenant"],
            )
            .unwrap(),
        );
        let resp = leader_unavailable_response(
            &axum::http::Method::PUT,
            "http",
            "/mybucket/mykey",
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            Some(2),
            Some(&build_peer_map()),
            Some(&counter),
            "unauthenticated",
        );
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        // Step C gate-1 S8 — the metric label MUST be the resolved
        // tenant id (or `"unauthenticated"` when no SigV4 ran), no
        // longer the legacy `"unknown"` placeholder.
        let bumped = counter.with_label_values(&["s3", "unauthenticated"]).get();
        assert_eq!(bumped, 1, "307 emission must bump the metric");
    }

    // === Integration — `GatewayError::ForwardToLeader` end-to-end ===
    //
    // ADR-042 §4 / ADR-014: the openraft follower hint surfaces as
    // `LogError::ForwardToLeader { leader_node_id }` through the
    // `write_with_forwarding` chain; the S3 adapter (`s3.rs::put_object`)
    // now calls that path, so the handler's match arm at the bottom of
    // `put_or_upload_part` must convert the typed variant to a 307. The
    // stub gateway below short-circuits at `write_with_forwarding` so
    // we exercise the integration without standing up a Raft cluster.

    /// Stub `GatewayOps` whose `write_with_forwarding` always returns
    /// `GatewayError::ForwardToLeader { leader_node_id }`. Used to
    /// drive the S3 handler's new arm end-to-end without a real
    /// openraft store. All other ops are no-ops or error out — the
    /// test only touches the PUT path.
    struct ForwardingStubGateway {
        leader_node_id: kiseki_common::ids::NodeId,
        shard_id: kiseki_common::ids::ShardId,
    }

    #[async_trait::async_trait]
    impl crate::ops::GatewayOps for ForwardingStubGateway {
        async fn read(
            &self,
            _req: crate::ops::ReadRequest,
        ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
            Err(GatewayError::NotFound("stub".into()))
        }
        async fn write(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            // Legacy `write` collapses `ForwardToLeader` onto
            // `Upstream` — match that contract for any caller that
            // bypasses `write_with_forwarding`.
            Err(GatewayError::Upstream(
                "stub: legacy write collapses ForwardToLeader".into(),
            ))
        }
        async fn write_with_forwarding(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            Err(GatewayError::ForwardToLeader {
                shard_id: self.shard_id,
                leader_node_id: self.leader_node_id,
            })
        }
        async fn make_namespace(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<(), crate::error::GatewayError> {
            Ok(())
        }
    }

    /// PUT against a follower whose openraft store surfaced
    /// `ForwardToLeader{leader_node_id=2}` must emit `307 Temporary
    /// Redirect` with `Location: http://10.0.0.2:9000/...`. Covers the
    /// new arm wired between `S3Adapter::put_object` (now calling
    /// `write_with_forwarding`) and `put_or_upload_part`'s match.
    #[tokio::test(flavor = "multi_thread")]
    async fn forward_to_leader_put_emits_307_with_peer_location() {
        let stub = ForwardingStubGateway {
            leader_node_id: kiseki_common::ids::NodeId(2),
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(7)),
        };
        let s3gw = S3Gateway::new(stub);
        let tenant = OrgId(uuid::Uuid::nil());
        let counter = std::sync::Arc::new(
            prometheus::IntCounterVec::new(
                prometheus::Opts::new(
                    "test_forward_to_leader_redirects_total",
                    "test counter for ForwardToLeader integration",
                ),
                &["protocol", "tenant"],
            )
            .unwrap(),
        );
        let app = s3_router_with_peers(
            s3gw,
            S3Access::Everybody(tenant),
            None,
            None,
            None,
            build_peer_map(),
            Some(counter.clone()),
        );
        let req = Request::builder()
            .method("PUT")
            .uri("/mybucket/mykey")
            .body(Body::from(&b"payload"[..]))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "ForwardToLeader{{leader_node_id=2}} must emit 307 (ADR-042 §4 / ADR-014)",
        );
        let loc = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .expect("Location header on 307")
            .to_str()
            .unwrap();
        assert_eq!(
            loc, "http://10.0.0.2:9000/mybucket/mykey",
            "Location must point at the leader's S3 endpoint from the peer map",
        );
        // The 307 path also bumps the
        // `kiseki_native_topology_stale_leader_redirects_total` metric
        // for `ForwardToLeader` (same code path as `LeaderUnavailable`).
        // Step C gate-1 S8 — the label is `"unauthenticated"` because
        // this PUT carries no `SigV4` Authorization header.
        let bumped = counter.with_label_values(&["s3", "unauthenticated"]).get();
        assert_eq!(
            bumped, 1,
            "ForwardToLeader 307 emission must bump the metric (ADR-008 rev 2 §Observability)",
        );
    }

    /// PUT against `ForwardToLeader{leader_node_id=99}` where node 99
    /// is NOT in the peer map falls back to 503 — the redirect helper
    /// can't construct a valid `Location:` without a peer entry, and
    /// silently dropping the redirect is preferable to a malformed
    /// Location header.
    #[tokio::test(flavor = "multi_thread")]
    async fn forward_to_leader_unknown_peer_falls_back_to_503() {
        let stub = ForwardingStubGateway {
            leader_node_id: kiseki_common::ids::NodeId(99),
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(7)),
        };
        let s3gw = S3Gateway::new(stub);
        let tenant = OrgId(uuid::Uuid::nil());
        let app = s3_router_with_peers(
            s3gw,
            S3Access::Everybody(tenant),
            None,
            None,
            None,
            build_peer_map(),
            None,
        );
        let req = Request::builder()
            .method("PUT")
            .uri("/mybucket/mykey")
            .body(Body::from(&b"payload"[..]))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "Unknown peer for ForwardToLeader must fall back to 503",
        );
        assert!(
            resp.headers().contains_key(axum::http::header::RETRY_AFTER),
            "503 fallback must carry Retry-After",
        );
    }

    // === Item 2 — extend 307 arm to DELETE / multipart finalize / bucket ops ===
    //
    // Today (pre-feat/s3-307-completion) only `put_or_upload_part` honored
    // `GatewayError::LeaderUnavailable` / `GatewayError::ForwardToLeader`.
    // The other mutation paths (`delete_or_abort`, `post_multipart`'s
    // `complete_multipart_upload` and `create_multipart_upload` branches,
    // and `create_bucket`'s `make_namespace`) collapsed all errors to
    // 500. These RED tests assert the same 307 contract on each verb;
    // they fail until the corresponding match arms are added to the
    // handlers.

    /// Stub gateway whose mutation paths return
    /// `GatewayError::ForwardToLeader{leader_node_id}`. Used to drive
    /// the 307 contract on each S3 verb without standing up Raft.
    struct ForwardToLeaderMutationStub {
        leader_node_id: kiseki_common::ids::NodeId,
        shard_id: kiseki_common::ids::ShardId,
    }

    #[async_trait::async_trait]
    impl crate::ops::GatewayOps for ForwardToLeaderMutationStub {
        async fn read(
            &self,
            _req: crate::ops::ReadRequest,
        ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
            Err(GatewayError::NotFound("stub".into()))
        }
        async fn write(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            Err(GatewayError::Upstream("legacy write".into()))
        }
        async fn write_with_forwarding(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            Err(GatewayError::ForwardToLeader {
                shard_id: self.shard_id,
                leader_node_id: self.leader_node_id,
            })
        }
        async fn delete_by_name(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<bool, crate::error::GatewayError> {
            Err(GatewayError::ForwardToLeader {
                shard_id: self.shard_id,
                leader_node_id: self.leader_node_id,
            })
        }
        async fn lookup_object_by_name(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<Option<kiseki_common::ids::CompositionId>, crate::error::GatewayError> {
            // Resolve by-name so DELETE proceeds to `delete()` rather
            // than the 204-on-missing fast path.
            Ok(Some(kiseki_common::ids::CompositionId(
                uuid::Uuid::from_u128(42),
            )))
        }
        async fn make_namespace(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<(), crate::error::GatewayError> {
            Err(GatewayError::ForwardToLeader {
                shard_id: self.shard_id,
                leader_node_id: self.leader_node_id,
            })
        }
        async fn start_multipart(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<crate::ops::Upload, crate::error::GatewayError> {
            Err(GatewayError::ForwardToLeader {
                shard_id: self.shard_id,
                leader_node_id: self.leader_node_id,
            })
        }
        async fn complete_parts(
            &self,
            _upload: &crate::ops::Upload,
            _name: Option<&str>,
            _parts: Option<&[ListedPart]>,
        ) -> Result<kiseki_common::ids::CompositionId, crate::error::GatewayError> {
            Err(GatewayError::ForwardToLeader {
                shard_id: self.shard_id,
                leader_node_id: self.leader_node_id,
            })
        }
    }

    /// Same shape as `ForwardToLeaderMutationStub` but returns
    /// `LeaderUnavailable{leader_hint=Some(2)}` from each mutation
    /// path. Asserts parity between the two error variants on the
    /// extended 307 arms.
    struct LeaderUnavailableMutationStub {
        leader_hint: Option<u64>,
        shard_id: kiseki_common::ids::ShardId,
    }

    #[async_trait::async_trait]
    impl crate::ops::GatewayOps for LeaderUnavailableMutationStub {
        async fn read(
            &self,
            _req: crate::ops::ReadRequest,
        ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
            Err(GatewayError::NotFound("stub".into()))
        }
        async fn write(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            Err(GatewayError::Upstream("legacy write".into()))
        }
        async fn write_with_forwarding(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, crate::error::GatewayError> {
            Err(GatewayError::LeaderUnavailable {
                shard_id: self.shard_id,
                leader_hint: self.leader_hint,
            })
        }
        async fn delete_by_name(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<bool, crate::error::GatewayError> {
            Err(GatewayError::LeaderUnavailable {
                shard_id: self.shard_id,
                leader_hint: self.leader_hint,
            })
        }
        async fn lookup_object_by_name(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<Option<kiseki_common::ids::CompositionId>, crate::error::GatewayError> {
            Ok(Some(kiseki_common::ids::CompositionId(
                uuid::Uuid::from_u128(42),
            )))
        }
        async fn make_namespace(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<(), crate::error::GatewayError> {
            Err(GatewayError::LeaderUnavailable {
                shard_id: self.shard_id,
                leader_hint: self.leader_hint,
            })
        }
        async fn start_multipart(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace_id: kiseki_common::ids::NamespaceId,
            _name: &str,
        ) -> Result<crate::ops::Upload, crate::error::GatewayError> {
            Err(GatewayError::LeaderUnavailable {
                shard_id: self.shard_id,
                leader_hint: self.leader_hint,
            })
        }
        async fn complete_parts(
            &self,
            _upload: &crate::ops::Upload,
            _name: Option<&str>,
            _parts: Option<&[ListedPart]>,
        ) -> Result<kiseki_common::ids::CompositionId, crate::error::GatewayError> {
            Err(GatewayError::LeaderUnavailable {
                shard_id: self.shard_id,
                leader_hint: self.leader_hint,
            })
        }
    }

    fn build_stub_app_forward_to_leader(
        counter: Option<std::sync::Arc<prometheus::IntCounterVec>>,
    ) -> Router {
        let stub = ForwardToLeaderMutationStub {
            leader_node_id: kiseki_common::ids::NodeId(2),
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(7)),
        };
        let s3gw = S3Gateway::new(stub);
        let tenant = OrgId(uuid::Uuid::nil());
        s3_router_with_peers(
            s3gw,
            S3Access::Everybody(tenant),
            None,
            None,
            None,
            build_peer_map(),
            counter,
        )
    }

    fn build_stub_app_leader_unavailable(
        counter: Option<std::sync::Arc<prometheus::IntCounterVec>>,
    ) -> Router {
        let stub = LeaderUnavailableMutationStub {
            leader_hint: Some(2),
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(7)),
        };
        let s3gw = S3Gateway::new(stub);
        let tenant = OrgId(uuid::Uuid::nil());
        s3_router_with_peers(
            s3gw,
            S3Access::Everybody(tenant),
            None,
            None,
            None,
            build_peer_map(),
            counter,
        )
    }

    fn test_counter() -> std::sync::Arc<prometheus::IntCounterVec> {
        std::sync::Arc::new(
            prometheus::IntCounterVec::new(
                prometheus::Opts::new(
                    format!("test_307_arm_extension_{}", uuid::Uuid::new_v4().simple()),
                    "test counter for extended 307 arm",
                ),
                &["protocol", "tenant"],
            )
            .unwrap(),
        )
    }

    // ----- DELETE object -----

    /// DELETE /bucket/key against a follower MUST emit 307 (not 500)
    /// when the gateway surfaces `ForwardToLeader`.
    #[tokio::test(flavor = "multi_thread")]
    async fn delete_object_forward_to_leader_emits_307() {
        let counter = test_counter();
        let app = build_stub_app_forward_to_leader(Some(counter.clone()));
        let req = Request::builder()
            .method("DELETE")
            .uri("/mybucket/mykey")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "DELETE on ForwardToLeader must emit 307, not 500",
        );
        let loc = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .expect("Location header")
            .to_str()
            .unwrap();
        assert_eq!(loc, "http://10.0.0.2:9000/mybucket/mykey");
        assert_eq!(
            counter.with_label_values(&["s3", "unauthenticated"]).get(),
            1,
            "307 must bump the metric with the unauthenticated tenant label",
        );
    }

    /// DELETE /bucket/key against a follower MUST emit 307 when the
    /// gateway surfaces `LeaderUnavailable` with a resolvable hint.
    #[tokio::test(flavor = "multi_thread")]
    async fn delete_object_leader_unavailable_emits_307() {
        let app = build_stub_app_leader_unavailable(None);
        let req = Request::builder()
            .method("DELETE")
            .uri("/mybucket/mykey")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "DELETE on LeaderUnavailable must emit 307, not 500",
        );
    }

    // ----- Multipart finalize (POST ?uploadId=...) -----

    /// POST /bucket/key?uploadId=X against a follower must emit 307
    /// when `CompleteMultipartUpload` surfaces `ForwardToLeader`.
    #[tokio::test(flavor = "multi_thread")]
    async fn complete_multipart_forward_to_leader_emits_307() {
        let app = build_stub_app_forward_to_leader(None);
        let req = Request::builder()
            .method("POST")
            .uri("/mybucket/mykey?uploadId=abc")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "CompleteMultipartUpload on ForwardToLeader must emit 307, not 500",
        );
        let loc = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .expect("Location header")
            .to_str()
            .unwrap();
        assert_eq!(loc, "http://10.0.0.2:9000/mybucket/mykey?uploadId=abc");
    }

    /// POST /bucket/key?uploadId=X against a follower must emit 307
    /// when `CompleteMultipartUpload` surfaces `LeaderUnavailable`.
    #[tokio::test(flavor = "multi_thread")]
    async fn complete_multipart_leader_unavailable_emits_307() {
        let app = build_stub_app_leader_unavailable(None);
        let req = Request::builder()
            .method("POST")
            .uri("/mybucket/mykey?uploadId=abc")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "CompleteMultipartUpload on LeaderUnavailable must emit 307, not 500",
        );
    }

    /// POST /bucket/key?uploads against a follower
    /// (`CreateMultipartUpload`) must emit 307 when `start_multipart`
    /// surfaces `ForwardToLeader`.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_multipart_forward_to_leader_emits_307() {
        let app = build_stub_app_forward_to_leader(None);
        let req = Request::builder()
            .method("POST")
            .uri("/mybucket/mykey?uploads")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "CreateMultipartUpload on ForwardToLeader must emit 307, not 500",
        );
    }

    // ----- create_bucket -----

    /// PUT /bucket against a follower (`CreateBucket` →
    /// `make_namespace`) must emit 307 when `make_namespace`
    /// surfaces `ForwardToLeader`.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_bucket_forward_to_leader_emits_307() {
        let app = build_stub_app_forward_to_leader(None);
        let req = Request::builder()
            .method("PUT")
            .uri("/mybucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "CreateBucket on ForwardToLeader must emit 307, not 500",
        );
        let loc = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .expect("Location header")
            .to_str()
            .unwrap();
        assert_eq!(loc, "http://10.0.0.2:9000/mybucket");
    }

    /// PUT /bucket against a follower must emit 307 when
    /// `make_namespace` surfaces `LeaderUnavailable`.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_bucket_leader_unavailable_emits_307() {
        let app = build_stub_app_leader_unavailable(None);
        let req = Request::builder()
            .method("PUT")
            .uri("/mybucket")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TEMPORARY_REDIRECT,
            "CreateBucket on LeaderUnavailable must emit 307, not 500",
        );
    }

    // === Item 3 — SigV4-resolved tenant on the metric ===

    /// PUT WITHOUT a `SigV4` Authorization header MUST label the metric
    /// `"unauthenticated"` — the new replacement for the legacy
    /// `"unknown"` label (no `SigV4` ran, so no resolved tenant).
    #[tokio::test(flavor = "multi_thread")]
    async fn unauthenticated_put_307_labels_metric_unauthenticated() {
        let counter = test_counter();
        let app = build_stub_app_forward_to_leader(Some(counter.clone()));
        let req = Request::builder()
            .method("PUT")
            .uri("/mybucket/mykey")
            .body(Body::from(&b"payload"[..]))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        let unauthed = counter.with_label_values(&["s3", "unauthenticated"]).get();
        assert_eq!(
            unauthed, 1,
            "Unauthenticated request must label the metric `unauthenticated` (not `unknown`)",
        );
    }

    /// ADR-058 D4: the name of the host is signed, so another node would
    /// refuse the request: the client is told to try again, not where to go.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_signed_put_is_not_redirected() {
        let (key, secret) = ("AKIAIOSFODNN7EXAMPLE", "wJalrXUtnFEMI/K7MDENG");
        let mut keys = crate::s3_auth::AccessKeyStore::new();
        let tenant = OrgId(uuid::Uuid::from_u128(0xABCD_EF01));
        keys.insert(key.to_owned(), secret.to_owned(), tenant);
        let stub = ForwardingStubGateway {
            leader_node_id: kiseki_common::ids::NodeId(2),
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(7)),
        };
        let app = s3_router_with_peers(
            S3Gateway::new(stub),
            S3Access::Judged(Arc::new(keys)),
            None,
            None,
            None,
            build_peer_map(),
            None,
        );
        let req = build_signed_put_request(key, secret, "/mybucket/mykey", b"payload");
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!resp.headers().contains_key("location"));
        assert!(resp.headers().contains_key("retry-after"));
    }

    /// Build a valid `SigV4`-signed PUT request using the same
    /// canonical-request / signing-key derivation as
    /// `kiseki_gateway::s3_auth`. Reuses the `pub(crate)` helpers in
    /// `s3_auth` so the test exercises the real
    /// `validate_request` code path end-to-end.
    fn build_signed_put_request(
        access_key: &str,
        secret: &str,
        path: &str,
        body: &[u8],
    ) -> Request<Body> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let timestamp = &crate::s3_list::iso_time(now.unwrap().as_secs() * 1000);
        let timestamp = &timestamp.replace(['-', ':'], "").replace(".000Z", "Z");
        let date = &timestamp[..8];
        let (region, service, host) = ("us-east-1", "s3", "localhost");
        let payload_hash = crate::s3_auth::hex_encode(crate::s3_auth::sha256(body).as_ref());
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", host.parse().unwrap());
        headers.insert("x-amz-content-sha256", payload_hash.parse().unwrap());
        headers.insert("x-amz-date", timestamp.parse().unwrap());
        let canonical = crate::s3_auth::canonical_request(
            &axum::http::Method::PUT,
            &path.parse().unwrap(),
            &headers,
            &["host", "x-amz-content-sha256", "x-amz-date"],
            &payload_hash,
        );
        let signer = crate::s3_auth::Signer::new(secret, timestamp, region, service);
        let sig_hex = signer.sign(&signer.of_request(&canonical.unwrap()));

        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{date}/{region}/{service}/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={sig_hex}",
        );

        Request::builder()
            .method("PUT")
            .uri(path)
            .header("host", host)
            .header("x-amz-content-sha256", &payload_hash)
            .header("x-amz-date", timestamp)
            .header("authorization", auth)
            .body(Body::from(body.to_vec()))
            .unwrap()
    }

    /// I-L7: without the tenant's key a name is neither found nor missing.
    /// Every verb on it says "retry", and "gone" after a shred. A multipart
    /// completion refused for the key can be repeated once it is back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_without_its_key_is_not_a_missing_object() {
        use kiseki_composition::sealing::DeltaCodecError;
        let ns = namespace_from_bucket("b");
        let (gw, keys) = crate::test_keys::gateway(ns);
        let gw = Arc::new(gw);
        let app = s3_router(
            crate::s3::S3Gateway::new(Arc::clone(&gw)),
            crate::test_keys::tenant(),
        );
        let send = |method: &'static str, uri: String| {
            let app = app.clone();
            async move {
                let req = Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::from("x"))
                    .unwrap();
                app.oneshot(req).await.unwrap().status()
            }
        };
        assert_eq!(send("PUT", "/b/known".into()).await, StatusCode::OK);
        let upload = gw
            .start_multipart(
                &Requester::unidentified(crate::test_keys::tenant()),
                ns,
                "mp",
            )
            .await
            .unwrap();
        gw.upload_part(&upload, 1, b"part").await.unwrap();

        for (verdict, want) in [
            (
                DeltaCodecError::KeyUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (DeltaCodecError::TenantShredded, StatusCode::GONE),
        ] {
            keys.set(Some(verdict));
            for method in ["GET", "HEAD", "DELETE", "PUT"] {
                for key in ["known", "unknown"] {
                    let got = send(method, format!("/b/{key}")).await;
                    assert_eq!(got, want, "{verdict:?}: {method} {key}");
                }
            }
            assert_eq!(send("GET", "/b".into()).await, want, "{verdict:?}: list");
            assert_eq!(send("GET", "/".into()).await, want, "{verdict:?}: buckets");
            if verdict == DeltaCodecError::KeyUnavailable {
                let refused = gw.complete_multipart(&upload, Some("mp")).await;
                assert!(
                    matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
                    "{refused:?}"
                );
                keys.set(None);
                gw.complete_multipart(&upload, Some("mp")).await.unwrap();
                assert_eq!(send("GET", "/b/mp".into()).await, StatusCode::OK);
                assert_eq!(send("GET", "/b/known".into()).await, StatusCode::OK);
            }
        }
    }

    /// An upload of `mp` in bucket `b`, over HTTP.
    struct Upload {
        app: Router,
        id: String,
    }

    impl Upload {
        async fn start() -> Self {
            let (gw, _keys) = crate::test_keys::gateway(namespace_from_bucket("b"));
            let app = s3_router(
                crate::s3::S3Gateway::new(Arc::new(gw)),
                crate::test_keys::tenant(),
            );
            let mut upload = Self {
                app,
                id: String::new(),
            };
            let started = upload.send("POST", "/b/mp?uploads", "").await.2;
            upload.id = field(&started, "UploadId");
            upload
        }

        async fn send(&self, method: &str, uri: &str, body: &str) -> (StatusCode, String, String) {
            let req = Request::builder().method(method).uri(uri);
            let req = req.body(Body::from(body.to_owned())).unwrap();
            let (head, body) = self.app.clone().oneshot(req).await.unwrap().into_parts();
            let etag = head.headers.get("etag").map(|v| v.to_str().unwrap());
            let etag = etag.unwrap_or_default().to_owned();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            (head.status, etag, String::from_utf8(body.to_vec()).unwrap())
        }

        async fn part(&self, number: u32, content: &str) -> String {
            let uri = format!("/b/mp?partNumber={number}&uploadId={}", self.id);
            let (status, etag, _) = self.send("PUT", &uri, content).await;
            assert_eq!(status, StatusCode::OK);
            etag
        }

        /// The status, and the error's code or nothing.
        async fn complete(&self, body: &str) -> (StatusCode, String) {
            let uri = format!("/b/mp?uploadId={}", self.id);
            let (status, _, answer) = self.send("POST", &uri, body).await;
            let refused = answer.contains("<Error>");
            (
                status,
                if refused {
                    field(&answer, "Code")
                } else {
                    String::new()
                },
            )
        }

        /// The object, once there is one.
        async fn object(&self) -> Option<String> {
            let (status, _, body) = self.send("GET", "/b/mp", "").await;
            (status == StatusCode::OK).then_some(body)
        }
    }

    fn field(xml: &str, name: &str) -> String {
        let xml = roxmltree::Document::parse(xml).unwrap();
        let mut all = xml.descendants();
        let field = all.find(|n| n.tag_name().name() == name).unwrap();
        field.text().unwrap().to_owned()
    }

    /// As the AWS SDKs write it.
    fn list(parts: &[(u32, &str)]) -> String {
        let part = |(number, etag): &(u32, &str)| {
            let etag = etag.replace('"', "&quot;");
            format!("<Part><ETag>{etag}</ETag><PartNumber>{number}</PartNumber></Part>")
        };
        let parts: String = parts.iter().map(part).collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             {parts}</CompleteMultipartUpload>"
        )
    }

    /// Clients send parts side by side, and send one again when the answer is
    /// lost. The object has each part once, in the order of their numbers; of
    /// two with the same number, the later one.
    #[tokio::test(flavor = "multi_thread")]
    async fn parts_make_the_object_in_the_order_of_their_numbers() {
        let upload = Upload::start().await;
        for (number, part) in [
            (10, "ten."),
            (2, "old."),
            (1, "one."),
            (2, "two, again."),
            (10, "ten."),
        ] {
            upload.part(number, part).await;
        }
        assert_eq!(upload.complete("").await.0, StatusCode::OK);
        assert_eq!(upload.object().await.unwrap(), "one.two, again.ten.");
    }

    /// The object has the parts that the client lists, and no others.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_client_says_which_parts_make_the_object() {
        let upload = Upload::start().await;
        let one = upload.part(1, "one.").await;
        upload.part(2, "two.").await;
        let three = upload.part(3, "three.").await;
        let done = upload.complete(&list(&[(1, &one), (3, &three)])).await;
        assert_eq!(done.0, StatusCode::OK, "{done:?}");
        assert_eq!(upload.object().await.unwrap(), "one.three.");
    }

    /// A client sends a part again with other content, and the first send
    /// arrives after the second. The client has the `ETag` of the second.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_part_that_the_client_did_not_mean_makes_no_object() {
        let upload = Upload::start().await;
        let one = upload.part(1, "one.").await;
        let two = upload.part(2, "new.").await;
        upload.part(2, "old.").await;
        let meant = list(&[(1, &one), (2, &two)]);
        let refused = (StatusCode::BAD_REQUEST, "InvalidPart".to_owned());
        assert_eq!(upload.complete(&meant).await, refused);
        assert_eq!(upload.object().await, None);
        upload.part(2, "new.").await;
        assert_eq!(upload.complete(&meant).await.0, StatusCode::OK);
        assert_eq!(upload.object().await.unwrap(), "one.new.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_that_does_not_fit_the_upload_changes_nothing() {
        let upload = Upload::start().await;
        let one = &upload.part(1, "one.").await;
        let two = &upload.part(2, "two.").await;
        let open = list(&[(1, one)]).replace("</CompleteMultipartUpload>", "");
        let other = list(&[(1, one)]).replace("CompleteMultipartUpload", "Other");
        for (body, code) in [
            (list(&[(1, one), (3, two)]), "InvalidPart"),
            (list(&[(1, two)]), "InvalidPart"),
            (list(&[(1, "\"not hex\"")]), "InvalidPart"),
            (list(&[(2, two), (1, one)]), "InvalidPartOrder"),
            (list(&[(1, one), (1, one)]), "InvalidPartOrder"),
            (list(&[]), "MalformedXML"),
            (
                list(&[(1, one)]).replace("PartNumber", "Number"),
                "MalformedXML",
            ),
            (open, "MalformedXML"),
            (other, "MalformedXML"),
            (" ".repeat(MAX_PART_LIST + 1), "MalformedXML"),
        ] {
            let refused = (StatusCode::BAD_REQUEST, code.to_owned());
            assert_eq!(upload.complete(&body).await, refused, "{body:.300}");
        }
        assert_eq!(upload.object().await, None);
        let both = list(&[(1, one), (2, two)]);
        assert_eq!(upload.complete(&both).await.0, StatusCode::OK);
        assert_eq!(upload.object().await.unwrap(), "one.two.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_part_has_a_number_from_1_to_10000() {
        let upload = Upload::start().await;
        for (number, status) in [
            (0, StatusCode::BAD_REQUEST),
            (1, StatusCode::OK),
            (10_000, StatusCode::OK),
            (10_001, StatusCode::BAD_REQUEST),
        ] {
            let uri = format!("/b/mp?partNumber={number}&uploadId={}", upload.id);
            let (got, ..) = upload.send("PUT", &uri, "part").await;
            assert_eq!(got, status, "part {number}");
        }
    }

    /// A list as other clients may write it: a prefix, fields that we do not
    /// know, one of them with the name of another, and every way to quote.
    #[test]
    fn a_list_is_read_however_it_is_written() {
        let list = "<?xml version='1.0'?><!-- c --><s:CompleteMultipartUpload \
            xmlns:s='http://s3.amazonaws.com/doc/2006-03-01/'>\n <s:Part>\n\
            <s:ChecksumCRC32>AA==</s:ChecksumCRC32><s:PartNumber> 1 </s:PartNumber>\
            <s:ETag>&#34;a<![CDATA[b]]>&quot;</s:ETag></s:Part><Other><ETag>x</ETag>\
            </Other><Part><Deep><ETag>y</ETag></Deep><Empty/><ETag>c</ETag>\
            <PartNumber>2</PartNumber></Part></s:CompleteMultipartUpload>\n";
        let parts = read_list(list).unwrap();
        let parts: Vec<_> = parts.iter().map(|p| (p.number, &*p.etag)).collect();
        assert_eq!(parts, [(1, "ab"), (2, "c")]);
        for wrong in [
            list.replace("<?xml", "<!DOCTYPE a><?xml"),
            list.replace("&#34;", "&other;"),
            format!("{list}{list}"),
            format!("{list}</Part>"),
            list.replace("</Deep>", "</Deeper>"),
            list.replace("<Empty/>", "</Part><Part/><Part>"),
        ] {
            assert!(read_list(&wrong).is_none(), "{wrong}");
        }
    }

    /// Anybody can send a list. One that is made for it costs a reader with a
    /// tree gigabytes, or seconds.
    #[test]
    fn a_list_takes_no_more_than_its_size() {
        let many = |n: usize, one: &dyn Fn(usize) -> String| (0..n).map(one).collect::<String>();
        let prefixes = many(60_000, &|i| format!(" xmlns:a{i}='a'"));
        let parts = many(100_000, &|_| "<Part xmlns='a'/>".into());
        let deep = many(200_000, &|_| "<a>".into());
        let root = "CompleteMultipartUpload";
        let began = std::time::Instant::now();
        for list in [
            format!("<{root}{prefixes}>{parts}</{root}>"),
            format!("<{root}><a{}/></{root}>", prefixes.replace("xmlns:", "")),
            format!("<{root}>{deep}</{root}>"),
        ] {
            assert!(list.len() < MAX_PART_LIST);
            assert_eq!(read_list(&list).map_or(0, |parts| parts.len()), 0);
        }
        let took = began.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    }

    /// The object has the bytes that the client meant, without the framing.
    /// Nothing is stored of a body that is not what the client says.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_framed_body_is_stored_without_its_frame() {
        let upload = Upload::start().await;
        let put = async |uri: &str, body: &'static str| {
            let req = Request::builder().method("PUT").uri(uri);
            let req = req
                .header("content-encoding", "aws-chunked")
                .header("x-amz-content-sha256", "STREAMING-UNSIGNED-PAYLOAD-TRAILER")
                .header("x-amz-decoded-content-length", "9")
                .header("x-amz-trailer", "x-amz-checksum-crc32")
                .body(Body::from(body));
            let answer = upload.app.clone().oneshot(req.unwrap()).await.unwrap();
            let status = answer.status();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8(body.to_vec()).unwrap())
        };
        let whole = "5\r\n12345\r\n4\r\n6789\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\r\n";
        let other = "5\r\n12345\r\n4\r\n6780\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\r\n";
        let part = format!("/b/mp?partNumber=1&uploadId={}", upload.id);
        for uri in ["/b/framed", &part] {
            let (status, answer) = put(uri, other).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(field(&answer, "Code"), "BadDigest");
        }
        let (status, ..) = upload.send("GET", "/b/framed", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        for uri in ["/b/framed", &part] {
            assert_eq!(put(uri, whole).await.0, StatusCode::OK);
        }
        assert_eq!(upload.send("GET", "/b/framed", "").await.2, "123456789");
        let complete = format!("/b/mp?uploadId={}", upload.id);
        assert_eq!(upload.send("POST", &complete, "").await.0, StatusCode::OK);
        assert_eq!(upload.object().await.as_deref(), Some("123456789"));
    }

    /// GET and HEAD say when an object was written, and so does the listing. A
    /// condition on the time goes by that.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_object_has_the_time_it_was_written() {
        let upload = Upload::start().await;
        let before = httpdate::fmt_http_date(std::time::SystemTime::now());
        upload.send("PUT", "/b/k", "content").await;
        let ask = async |method: &str, conditions: &[(&str, &str)]| {
            let mut req = Request::builder().method(method).uri("/b/k");
            for (name, value) in conditions {
                req = req.header(*name, *value);
            }
            let req = req.body(Body::empty()).unwrap();
            let answer = upload.app.clone().oneshot(req).await.unwrap();
            let time = answer.headers().get("last-modified").cloned();
            (answer.status().as_u16(), time)
        };
        let seconds = |date: &str| httpdate_to_epoch(date).unwrap();
        let (_, time) = ask("GET", &[]).await;
        let time = time.unwrap().to_str().unwrap().to_owned();
        assert!((seconds(&before)..seconds(&before) + 60).contains(&seconds(&time)));
        for method in ["HEAD", "GET"] {
            assert_eq!(ask(method, &[]).await.1.unwrap(), time.as_str());
        }
        let range = ask("GET", &[("range", "bytes=0-2")]).await;
        assert_eq!((range.0, range.1.unwrap().to_str().unwrap()), (206, &*time));
        let (_, _, list) = upload.send("GET", "/b?list-type=2", "").await;
        let listed = field(&list, "LastModified");
        assert_eq!(listed[..10], iso_day(&time), "{listed} {time}");
        let old = "Mon, 21 Apr 2025 14:00:00 GMT";
        let (since, not_since) = ("if-modified-since", "if-unmodified-since");
        for (conditions, status) in [
            (&[(since, &*time)][..], 304),
            (&[(since, old)], 200),
            (&[(not_since, &*time)], 200),
            (&[(not_since, old)], 412),
            // The ETag says more.
            (&[(since, &*time), ("if-none-match", "\"other\"")], 200),
            (&[(not_since, old), ("if-match", "*")], 200),
        ] {
            for method in ["GET", "HEAD"] {
                let got = ask(method, conditions).await.0;
                assert_eq!(got, status, "{method} {conditions:?}");
            }
        }
        // The rest of an object is for who has the start of the same one.
        let etag = upload.send("GET", "/b/k", "").await.1;
        for (begun, status) in [
            (&*etag, 206),
            (&time, 206),
            (old, 200),
            ("\"other\"", 200),
            ("nonsense", 200),
        ] {
            let conditions = [("range", "bytes=3-"), ("if-range", begun)];
            assert_eq!(ask("GET", &conditions).await.0, status, "{begun}");
        }
    }

    /// `2026-12-26` of an HTTP date.
    fn iso_day(date: &str) -> String {
        let parts: Vec<&str> = date.split(' ').collect();
        let months = "JanFebMarAprMayJunJulAugSepOctNovDec";
        let month = months.find(parts[2]).unwrap() / 3 + 1;
        format!("{}-{month:02}-{}", parts[3], parts[1])
    }

    /// What was replaced is no object of the bucket, and what is not a listing
    /// is not answered with one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bucket_lists_its_keys() {
        let upload = Upload::start().await;
        for body in ["first", "second one"] {
            upload.send("PUT", "/b/d/k%26", body).await;
        }
        for uri in ["/b", "/b?list-type=2", "/b/?list-type=2&x-id=ListObjectsV2"] {
            let (status, _, list) = upload.send("GET", uri, "").await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(list.matches("<Key>").count(), 1, "{list}");
            assert_eq!(field(&list, "Key"), "d/k&");
            assert_eq!(field(&list, "Size"), "10");
            let (_, etag, _) = upload.send("GET", "/b/d/k%26", "").await;
            assert_eq!(field(&list, "ETag"), etag);
        }
        let (_, _, list) = upload.send("GET", "/b?delimiter=/", "").await;
        assert_eq!(list.matches("<Prefix>d/</Prefix>").count(), 1, "{list}");
        assert!(!list.contains("<Key>"), "{list}");
        let (status, _, answer) = upload.send("GET", "/b?location", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(answer.contains("<LocationConstraint "), "{answer}");
        let (status, _, answer) = upload.send("GET", "/b?versioning", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!answer.contains("<Status>"), "{answer}");
        let (status, _, answer) = upload.send("GET", "/b?max-keys=x", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(field(&answer, "Code"), "InvalidArgument");
    }

    /// `?tagging` makes another request of a PUT and of a DELETE. Taken for one
    /// without, it would overwrite the object or delete it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_we_do_not_read_is_refused() {
        let upload = Upload::start().await;
        upload.send("PUT", "/b/k", "content").await;
        let part = format!("/b/k?uploadId={}", upload.id);
        for (method, uri, status) in [
            ("PUT", "/b/k?tagging", 501),
            ("PUT", "/b/k?acl=", 501),
            ("PUT", "/b/k?retention&x-id=PutObjectRetention", 501),
            ("PUT", &part, 400),
            ("PUT", "/b/k?partNumber=1", 400),
            ("DELETE", "/b/k?tagging", 501),
            ("DELETE", "/b/k?versionId=7", 501),
            ("GET", "/b/k?tagging", 501),
            ("GET", "/b/k?partNumber=1", 501),
            ("GET", &part, 501),
            ("HEAD", "/b/k?versionId=7", 501),
            ("POST", "/b/k?restore", 501),
            // Who keeps no rights keeps no policy.
            ("PUT", "/b?policy", 501),
            ("PUT", "/b?%70olicy", 501),
            ("DELETE", "/b?policy", 501),
            ("GET", "/b?policy", 501),
            ("HEAD", "/b?policy", 501),
            ("GET", "/new?policy", 404),
            ("PUT", "/new?acl", 501),
            ("DELETE", "/b?cors", 501),
            ("GET", "/b?versions", 501),
            ("GET", "/b/?uploads=", 501),
            ("GET", "/b?anything=else", 501),
            // A client that saves a download, and one with a signed URL.
            ("GET", "/b/k?versionId=null&response-content-type=a", 200),
            ("HEAD", "/b/k?X-Amz-Signature=0&X-Amz-Expires=9", 200),
            ("PUT", "/b/k?x-amz-copy-source=%2Fb%2Fother", 501),
            (
                "PUT",
                "/b/k?X-Amz-Copy-Source=%2Fb%2Fother&x-id=CopyObject",
                501,
            ),
            ("PUT", "/b/k?x-amz-checksum-sha256=AAAA", 501),
            ("PUT", "/b/k?x-amz-content-sha256=00", 501),
            ("PUT", "/b/k?x-amz-tagging=a%3Db", 501),
            (
                "GET",
                "/b/k?x-amz-content-sha256=UNSIGNED-PAYLOAD&x-id=GetObject",
                200,
            ),
            ("GET", "/b/k?AWSAccessKeyId=a&Signature=b&Expires=9", 200),
            ("HEAD", "/new", 404),
        ] {
            let got = upload.send(method, uri, "<Tagging/>").await.0;
            assert_eq!(got.as_u16(), status, "{method} {uri}");
        }
        assert_eq!(upload.send("GET", "/b/k", "").await.2, "content");
        let gone = upload.send("DELETE", "/b/k?versionId=null&x-id=DeleteObject", "");
        assert_eq!(gone.await.0, StatusCode::NO_CONTENT);
        let gone = upload.send("GET", "/b/k", "").await.0;
        assert_eq!(gone, StatusCode::NOT_FOUND);
    }

    /// What we do not understand is no reason to overwrite.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_condition_is_never_ignored() {
        let upload = Upload::start().await;
        let send = |method: &str, uri: &str, conditions: &[(&str, &str)]| {
            let mut req = Request::builder().method(method).uri(uri);
            for (name, value) in conditions {
                req = req.header(*name, *value);
            }
            let answer = upload
                .app
                .clone()
                .oneshot(req.body(Body::from("new")).unwrap());
            async move { answer.await.unwrap().status() }
        };
        let (_, etag, _) = upload.send("PUT", "/b/k", "first").await;
        let (absent, is, other) = ("if-none-match", "if-match", uuid::Uuid::nil().to_string());
        let both = format!("{etag}, \"{other}\"");
        for (conditions, status) in [
            (&[(absent, "*")][..], StatusCode::PRECONDITION_FAILED),
            (&[(is, other.as_str())], StatusCode::PRECONDITION_FAILED),
            (&[(is, "\"an md5\"")], StatusCode::PRECONDITION_FAILED),
            (&[(is, "")], StatusCode::PRECONDITION_FAILED),
            (&[(is, "*")], StatusCode::NOT_IMPLEMENTED),
            (&[(is, &etag), (is, &other)], StatusCode::NOT_IMPLEMENTED),
            (&[(is, &both)], StatusCode::NOT_IMPLEMENTED),
            (&[(is, &etag), (absent, "*")], StatusCode::NOT_IMPLEMENTED),
            (&[(absent, &other)], StatusCode::NOT_IMPLEMENTED),
        ] {
            assert_eq!(
                send("PUT", "/b/k", conditions).await,
                status,
                "{conditions:?}"
            );
        }
        upload.part(1, "part").await;
        let complete = format!("/b/mp?uploadId={}", upload.id);
        for condition in [(absent, "*"), (is, &etag)] {
            let status = send("POST", &complete, &[condition]).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        }
        assert_eq!(upload.object().await, None);
        for condition in [(absent, "*"), (is, &etag)] {
            let status = send("DELETE", "/b/k", &[condition]).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        }
        let copy = send("PUT", "/b/k", &[("x-amz-copy-source", "/b/other")]).await;
        assert_eq!(copy, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(upload.send("GET", "/b/k", "").await.2, "first");
        assert_eq!(send("PUT", "/b/k", &[(is, &etag)]).await, StatusCode::OK);
        assert_eq!(upload.send("GET", "/b/k", "").await.2, "new");
    }

    /// S3 clients read the answers as XML, whatever the key.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_answers_say_a_key_as_it_is() {
        let upload = Upload::start().await;
        let (_, _, started) = upload.send("POST", "/b/a%26b%3C%22c%0A?uploads", "").await;
        assert_eq!(field(&started, "Key"), "a&b<\"c\n");
        assert_eq!(field(&started, "Bucket"), "b");
        let odd = "\u{85}\u{fffd}\u{fffd}";
        let (_, _, answer) = upload
            .send("POST", "/b/%C2%85%01%EF%BF%BF?uploads", "")
            .await;
        assert_eq!(field(&answer, "Key"), odd);
        let (status, _, answer) = upload.send("POST", "/b/k?uploadId=%3Ca%26", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(field(&answer, "Message").contains("<a&"), "{answer}");
        let id = field(&started, "UploadId");
        let key = "a%26b%3C%22c%0A";
        let part = format!("/b/{key}?partNumber=1&uploadId={id}");
        upload.send("PUT", &part, "one.").await;
        let done = format!("/b/{key}?uploadId={id}");
        let (_, etag, done) = upload.send("POST", &done, "").await;
        assert_eq!(field(&done, "Key"), "a&b<\"c\n");
        assert_eq!(field(&done, "ETag"), etag);
    }

    /// An upload makes the object that it was started for, and no other: who
    /// may write one key may not write another by completing it there.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_upload_is_completed_under_the_key_it_was_started_with() {
        let upload = Upload::start().await;
        upload.part(1, "part").await;
        let other = format!("/b/other?uploadId={}", upload.id);
        let part = format!("{other}&partNumber=2");
        for (method, path, body) in [
            ("POST", &other, ""),
            ("PUT", &part, "x"),
            ("DELETE", &other, ""),
        ] {
            let (status, _, answer) = upload.send(method, path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {answer}");
        }
        assert_eq!(
            upload.send("GET", "/b/other", "").await.0,
            StatusCode::NOT_FOUND
        );
        let own = format!("/b/mp?uploadId={}", upload.id);
        assert_eq!(upload.send("POST", &own, "").await.0, StatusCode::OK);
        assert_eq!(upload.object().await.as_deref(), Some("part"));
    }

    /// @lemma I-Acc2. An `ETag` is an object's id, and no way in: not for the
    /// version that has the name, and not for one that was replaced.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_is_a_name_also_if_it_looks_like_an_id() {
        let upload = Upload::start().await;
        let (_, old, _) = upload.send("PUT", "/b/k", "old").await;
        let (_, new, _) = upload.send("PUT", "/b/k", "new").await;
        for id in [&old, &new] {
            let path = format!("/b/{}", id.trim_matches('"'));
            for method in ["GET", "HEAD"] {
                let (status, ..) = upload.send(method, &path, "").await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
            }
            let (status, ..) = upload.send("DELETE", &path, "").await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(upload.send("GET", "/b/k", "").await.2, "new");
        // It is a name like any other.
        let path = format!("/b/{}", old.trim_matches('"'));
        upload.send("PUT", &path, "named").await;
        assert_eq!(upload.send("GET", &path, "").await.2, "named");
    }
}
