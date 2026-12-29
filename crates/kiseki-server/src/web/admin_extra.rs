#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::ref_option,
    clippy::manual_strip,
    clippy::map_unwrap_or,
    clippy::similar_names,
    clippy::doc_markdown,
    clippy::default_trait_access
)]
//! Operator + user visibility HTTP endpoints.
//!
//! These routes back the new dashboard tabs (Topology, Pools, Tenants,
//! Audit) and the new `kiseki-admin` subcommands (`shards`,
//! `forwarding`, `tenant`, `audit query`, `snapshot`, `drain`, `keys`,
//! `config show`). They are deliberately read-mostly and JSON-only so
//! both the htmx fragments and the stdlib-only `kiseki-admin` binary
//! can consume them without per-tab framing logic.
//!
//! Hard constraint (per the implementer scope): do NOT extend
//! `/cluster/info`'s JSON shape — Step C owns that contract. All new
//! data lives under `/admin/*` so older clients are unaffected.
//!
//! Auth posture matches the rest of `/ui/*` and `/admin/*`: the
//! metrics HTTP server is operator-only (firewalled to admin VLANs in
//! production). A proper RBAC gate is tracked separately in
//! `specs/findings/2026-05-15-ui-cli-followups.md`.

use kiseki_audit::{audit_text, AuditText, Reported, Typed};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::Router;

use crate::cluster_control::state_machine::namespace_uuid;
use kiseki_audit::store::AuditOps;
use kiseki_audit::AuditQuery;
use kiseki_control::tenant::TenantStore;

use super::api::UiState;
use super::tenant_reads::{
    api_list_namespaces, api_list_projects, api_list_workloads, api_tenant_describe,
};

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Extend the UI router with the operator-visibility endpoints.
///
/// Returned as a separate router so unit tests can mount the new
/// surface in isolation without bringing up the full UiState.
pub fn admin_extra_routes() -> Router<UiState> {
    Router::new()
        // --- Topology tab ---
        .route("/admin/topology/shards", get(api_topology_shards))
        .route("/admin/topology/shards/split", post(api_split_shard))
        .route("/admin/topology/shards/merge", post(api_merge_shards))
        .route(
            "/admin/topology/namespaces",
            post(api_create_sharded_namespace),
        )
        // ADR-024 2026-05-31 amendment §"three-tier durability":
        // per-namespace size-band pool selector + tier-policy POST.
        .route(
            "/admin/topology/namespaces/{namespace_id}/size-band-pools",
            post(api_set_namespace_size_band_pools),
        )
        .route(
            "/admin/topology/namespaces/{namespace_id}/tier-policy",
            post(api_set_namespace_tier_policy),
        )
        .route(
            "/admin/topology/namespaces/{namespace_id}/read-staleness",
            post(api_set_namespace_read_staleness),
        )
        // The routes above, and no other.
        .route_layer(axum::middleware::from_fn(not_the_audit_segments))
        .route("/admin/topology/forwarding", get(api_topology_forwarding))
        .route(
            "/ui/fragment/topology-shards",
            get(fragment_topology_shards),
        )
        .route(
            "/ui/fragment/topology-forwarding",
            get(fragment_topology_forwarding),
        )
        // --- Pools tab ---
        .route("/admin/pools", get(api_pools))
        .route("/ui/fragment/pools-table", get(fragment_pools_table))
        // ADR-030 amendment §"admin-driven metadata device role" —
        // cluster-wide aggregation of per-node metadata-capacity
        // gauges → `cluster_max_files` estimate.
        .route(
            "/admin/storage/cluster-capacity",
            get(api_cluster_metadata_capacity),
        )
        // ADR-048 §"Backpressure" + I-SE6 — slab-EC compactor
        // backlog per pool; gateway gates async-ack on this.
        .route("/admin/storage/compactor", get(api_compactor_backlog))
        // --- Device / pool resize (ADR-025 StorageAdminService bridge) ---
        .route("/admin/storage/devices", get(api_list_devices))
        .route("/admin/storage/devices/add", post(api_add_device))
        .route("/admin/storage/devices/remove", post(api_remove_device))
        .route("/admin/storage/devices/evacuate", post(api_evacuate_device))
        .route("/admin/storage/pools/rebalance", post(api_rebalance_pool))
        .route(
            "/admin/storage/pools/thresholds",
            post(api_set_pool_thresholds),
        )
        // --- Pool CRUD (ADR-024 2026-05-31 amendment) ---
        .route("/admin/storage/pools", get(api_list_pools_admin))
        .route("/admin/storage/pools/{pool}", get(api_describe_pool))
        .route("/admin/storage/pools/create", post(api_create_pool))
        // --- Tenants tab ---
        .route("/admin/tenants/orgs", get(api_list_orgs))
        .route("/admin/tenants/orgs", post(api_create_org))
        .route("/admin/tenants/projects", get(api_list_projects))
        .route("/admin/tenants/projects", post(api_create_project))
        .route("/admin/tenants/workloads", get(api_list_workloads))
        .route("/admin/tenants/workloads", post(api_create_workload))
        .route("/admin/tenants/namespaces", get(api_list_namespaces))
        .route("/admin/tenants/namespaces", post(api_create_namespace))
        .route("/admin/tenants/describe", get(api_tenant_describe))
        .route("/admin/tenants/delete", post(api_tenant_delete))
        .route("/ui/fragment/tenants-table", get(fragment_tenants_table))
        // --- Audit tab ---
        .route("/admin/audit/query", get(api_audit_query))
        .route("/ui/fragment/audit-table", get(fragment_audit_table))
        // --- Config show ---
        .route("/admin/config", get(api_admin_config))
        // --- Keys ---
        .route("/admin/keys/status", get(api_keys_status))
        .route("/admin/keys/rotate", post(api_keys_rotate))
        .route("/admin/keys/shred", post(api_keys_shred))
        // --- whoami (D6) ---
        .route("/admin/whoami", get(api_whoami))
        // --- Snapshots ---
        .route("/admin/snapshots", get(api_list_snapshots))
        .route("/admin/snapshots", post(api_create_snapshot))
        .route("/admin/snapshots/restore", post(api_restore_snapshot))
        // --- Drain ---
        .route("/admin/drains", get(api_list_drains))
        .route("/admin/drains", post(api_drain))
        .route("/admin/drains/cancel", post(api_drain_cancel))
}

// ---------------------------------------------------------------------------
// Topology — shards & redirects
// ---------------------------------------------------------------------------

async fn api_topology_shards(State(state): State<UiState>) -> impl IntoResponse {
    let shards = super::api::build_shards_for_test(&state).await;
    axum::Json(serde_json::json!({
        "node_id": state.node_info.node_id,
        "shards": shards,
    }))
}

/// Resolve the local node's data-port URL (`http://127.0.0.1:PORT`)
/// from `KISEKI_DATA_ADDR`, defaulting to 9100. The split/merge
/// bridges below dial this URL to invoke the local
/// `StorageAdminService` gRPC.
///
/// D38b S1 review F2: with `KISEKI_MGMT_ADDR` set, `StorageAdminService`
/// is on the management listener, so the bridges dial that port instead.
fn local_data_endpoint_url() -> String {
    local_admin_endpoint_url(
        std::env::var("KISEKI_DATA_ADDR").ok().as_deref(),
        std::env::var("KISEKI_MGMT_ADDR").ok().as_deref(),
    )
}

/// [`local_data_endpoint_url`] from the two variables' values.
fn local_admin_endpoint_url(data_addr: Option<&str>, mgmt_addr: Option<&str>) -> String {
    let data_addr = mgmt_addr
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(data_addr)
        .unwrap_or("0.0.0.0:9100");
    // A listener on the unspecified address is reachable on loopback; one
    // bound to a specific interface (a management-network IP) only there.
    match data_addr.parse::<std::net::SocketAddr>() {
        Ok(addr) if addr.ip().is_unspecified() => format!("http://127.0.0.1:{}", addr.port()),
        Ok(addr) => format!("http://{addr}"),
        Err(_) => "http://127.0.0.1:9100".to_owned(),
    }
}

/// Map a tonic `Status` to the right HTTP code + JSON body. Mirrors
/// the kiseki-storage CLI's status formatter so HTTP and CLI users
/// see consistent error shapes.
fn grpc_status_to_http(status: &tonic::Status) -> axum::http::StatusCode {
    use axum::http::StatusCode;
    match status.code() {
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::FailedPrecondition => StatusCode::CONFLICT,
        tonic::Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Connect to the local data-port gRPC service. Single-shot (no
/// pool) — split/merge are rare admin ops.
async fn dial_local_storage_admin(
) -> Result<tonic::transport::Channel, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    use axum::http::StatusCode;
    let endpoint_url = local_data_endpoint_url();
    let endpoint = tonic::transport::Endpoint::from_shared(endpoint_url.clone())
        .map(|e| e.timeout(std::time::Duration::from_secs(30)))
        .map_err(|err| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({
                    "error": format!("invalid local data endpoint ({endpoint_url}): {err}"),
                })),
            )
        })?;
    endpoint.connect().await.map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            axum::Json(serde_json::json!({
                "error": format!("connect to local data port: {err}"),
                "endpoint": endpoint_url,
            })),
        )
    })
}

/// `POST /admin/topology/shards/split` — split a shard via the
/// `StorageAdminService.SplitShard` gRPC on the local node's data
/// port. Closes #59 by exposing the existing ADR-033 §4 hook over
/// HTTP so the `kiseki-admin shard split` CLI (stdlib-only HTTP)
/// can drive multi-shard topology mutations without a tonic
/// dependency.
///
/// Body: `{"shard_id": "<uuid>", "pivot_key": "<32-hex>"?}`. Empty
/// `pivot_key` lets the gRPC handler default to the source range's
/// midpoint (the common case for operator-initiated splits).
///
/// All leader-forwarding + 15 s retry semantics live in the gRPC
/// handler (`storage_admin::split_shard`); this is a thin HTTP →
/// gRPC bridge.
async fn api_split_shard(
    State(state): State<UiState>,
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    use kiseki_proto::v1::SplitShardRequest;

    let parsed: serde_json::Value = if body.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": format!("invalid JSON body: {e}"),
                    })),
                );
            }
        }
    };
    let shard_id = parsed
        .get("shard_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if shard_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "shard_id is required",
            })),
        );
    }
    let pivot_key = parsed
        .get("pivot_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);

    match client
        .split_shard(SplitShardRequest {
            shard_id: shard_id.clone(),
            pivot_key,
        })
        .await
    {
        Ok(resp) => {
            let r = resp.into_inner();
            (
                StatusCode::OK,
                axum::Json(serde_json::json!({
                    "node_id": state.node_info.node_id,
                    "source_shard_id": shard_id,
                    "left_shard_id": r.left_shard_id,
                    "right_shard_id": r.right_shard_id,
                    "committed_at_log_index": r.committed_at_log_index,
                })),
            )
        }
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({
                "error": status.message().to_string(),
                "grpc_code": format!("{:?}", status.code()),
            })),
        ),
    }
}

/// `POST /admin/topology/shards/merge` — merge two adjacent shards
/// via `StorageAdminService.MergeShards`. The upper one takes the keys
/// of both and stays, whichever is named first (ADR-034 §2a).
///
/// Body: `{"left_shard_id": "<uuid>", "right_shard_id": "<uuid>"}`.
async fn api_merge_shards(
    State(state): State<UiState>,
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    use kiseki_proto::v1::MergeShardsRequest;

    let parsed: serde_json::Value = if body.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": format!("invalid JSON body: {e}"),
                    })),
                );
            }
        }
    };
    let left_shard_id = parsed
        .get("left_shard_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let right_shard_id = parsed
        .get("right_shard_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if left_shard_id.is_empty() || right_shard_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "left_shard_id and right_shard_id are required",
            })),
        );
    }

    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);

    match client
        .merge_shards(MergeShardsRequest {
            left_shard_id: left_shard_id.clone(),
            right_shard_id: right_shard_id.clone(),
        })
        .await
    {
        Ok(resp) => {
            let r = resp.into_inner();
            (
                StatusCode::OK,
                axum::Json(serde_json::json!({
                    "node_id": state.node_info.node_id,
                    "left_shard_id": left_shard_id,
                    "right_shard_id": right_shard_id,
                    "merged_shard_id": r.merged_shard_id,
                    "committed_at_log_index": r.committed_at_log_index,
                })),
            )
        }
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({
                "error": status.message().to_string(),
                "grpc_code": format!("{:?}", status.code()),
            })),
        ),
    }
}

/// ADR-059 D8: the list that `tenant`'s settings give a new namespace, if it has any.
async fn list_of_new_namespace(
    state: &UiState,
    tenant: kiseki_common::ids::OrgId,
    namespace: kiseki_common::ids::NamespaceId,
) -> Result<
    Option<kiseki_composition::rights::SealedRecord>,
    kiseki_gateway::mem_gateway::rights::RightsUnavailable,
> {
    match &state.rights {
        Some(kept) => kept.list_of_an_operators(tenant, namespace).await,
        None => Ok(None),
    }
}

/// The place of the audit log's segments is the cluster's: it makes it by itself, and an
/// operator who could change it could make the records of operations unreadable (`I-NG7`).
fn is_audit_segments(named: &str) -> bool {
    namespace_uuid(named) == kiseki_common::ids::NamespaceId::AUDIT_SEGMENTS.0
}

async fn not_the_audit_segments(
    named: axum::extract::RawPathParams,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // As the routes see them, however they were escaped.
    if named.iter().any(|(_, name)| is_audit_segments(name)) {
        return no_such_change().into_response();
    }
    next.run(req).await
}

fn no_such_change() -> AdminReply {
    let why = "this namespace is the cluster's own: it has the segments of the audit log";
    (
        axum::http::StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({ "error": why })),
    )
}

/// `POST /admin/topology/namespaces` — create a namespace whose
/// `NamespaceShardMap` already covers N shards at inception (#68,
/// blocks #66 fix 2). The internal API `compute_shard_ranges` +
/// `ControlCommand::CreateNamespace` already exists; this route is
/// the thin admin-HTTP surface that lets `kiseki-admin` (and
/// `infra/gcp/scripts/setup-shards.sh`) drive it.
///
/// Body: `{"namespace_id": "<utf-8 id>", "tenant_id": "<uuid>",
/// "shards": <u32>?}`. `shards` defaults to
/// `compute_initial_shards(default_config, active_node_count)` —
/// typically `3 × node_count` capped at 64.
///
/// Response: `{"namespace_id": ..., "shard_count": N,
/// "shards": [{"shard_id", "range_start", "range_end",
/// "leader_node"}, ...]}` — the full topology the apply hooks
/// will install across the cluster.
///
/// Idempotent: a repeat call with the same `namespace_id` returns
/// 409 with `existing_shard_count` so callers can no-op without
/// parsing the error message. Mirrors the convention `api_create_org`
/// uses for orgs.
#[allow(clippy::too_many_lines)] // single linear flow: parse → validate → build → submit → format
async fn api_create_sharded_namespace(
    State(state): State<UiState>,
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_common::ids::{NodeId, OrgId};
    use kiseki_control::shard_topology::{
        compute_initial_shards, compute_shard_ranges, ShardTopologyConfig,
    };

    let (Some(cluster_control), Some(cluster_control_store)) = (
        state.cluster_control.as_ref(),
        state.cluster_control_store.as_ref(),
    ) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "error": "cluster control not wired (single-node deploy?)"
            })),
        );
    };

    let parsed: serde_json::Value = if body.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => match unknown_field(&v) {
                None => v,
                // Ignored, a misspelled `compliance_tags` would leave the
                // caller believing that the tag applies (I-K9).
                Some(field) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({
                            "error": format!("unknown field {field}")
                        })),
                    )
                }
            },
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": format!("invalid JSON body: {e}"),
                    })),
                );
            }
        }
    };

    let namespace_id = parsed
        .get("namespace_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if namespace_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "namespace_id is required",
            })),
        );
    }
    if is_audit_segments(namespace_id) {
        return no_such_change();
    }
    // The control plane keeps it as a string, and every gateway asks for it
    // in this form, a bucket's name as the id S3 derives from it. In another,
    // its shard map and its tags would bind nothing.
    let namespace_id = namespace_uuid(namespace_id).to_string();
    let tenant_id_str = parsed
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tenant_id = match uuid::Uuid::parse_str(&tenant_id_str) {
        Ok(u) => OrgId(u),
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": format!("tenant_id must be a UUID: {e}"),
                })),
            );
        }
    };
    let requested_shards = parsed.get("shards").and_then(serde_json::Value::as_u64);

    // ADR-045 §D3: optional tier policy — array of {tier, quota_bytes}
    // in spill order. Absent → empty (default fastest-fit placement).
    let tier_policy: Vec<kiseki_composition::namespace::TierQuota> = parsed
        .get("tier_policy")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let tier = e.get("tier")?.as_str()?.to_owned();
                    let quota_bytes = e
                        .get("quota_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    Some(kiseki_composition::namespace::TierQuota { tier, quota_bytes })
                })
                .collect()
        })
        .unwrap_or_default();

    // ADR-024 2026-05-31 amendment §"three-tier durability" — optional
    // per-namespace size-band pool selector. JSON shape:
    //   "size_band_pools": { "inline": "<pool>", "replicated": "<pool>",
    //                        "ec": "<pool>" }
    // Any missing field falls through to the cluster default chain.
    // Absent entirely → empty selector (all defaults).
    let size_band_pools = parsed
        .get("size_band_pools")
        .and_then(|v| v.as_object())
        .map(
            |obj| kiseki_composition::namespace::NamespaceSizeBandPools {
                inline: obj
                    .get("inline")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                replicated: obj
                    .get("replicated")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                ec: obj.get("ec").and_then(|v| v.as_str()).map(str::to_owned),
            },
        )
        .unwrap_or_default();

    let compliance_tags = match parsed_tags(&parsed) {
        Ok(tags) => tags,
        Err(refused) => return refused,
    };

    // Idempotent re-invocation: if the namespace already exists, echo
    // the current shard count back with 409 so the caller can no-op
    // without parsing an error string.
    if let Some(existing) = cluster_control.namespace(&namespace_id).await {
        let n = existing.shards.len();
        return (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "error": "namespace already exists; nothing was changed, its tags and policy stay",
                "namespace_id": namespace_id,
                "existing_shard_count": n,
            })),
        );
    }

    // Active node list from the raft_peers field (always populated on
    // a multi-node cluster). Single-node deployments degrade to
    // [NodeId(self)] so the apply hook still fires.
    let mut active_nodes: Vec<NodeId> = state
        .node_info
        .raft_peers
        .iter()
        .map(|(id, _)| NodeId(*id))
        .collect();
    // #342 (I-N1/I-N2): a draining node takes no new shard placements.
    let draining = cluster_control.draining_nodes().await;
    active_nodes.retain(|n| !draining.contains(n));
    if active_nodes.is_empty() {
        active_nodes.push(NodeId(state.node_info.node_id));
    }

    let config = ShardTopologyConfig::default();
    let shard_count = match requested_shards {
        Some(n) if n > 0 => match u32::try_from(n) {
            Ok(v) => v,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": "shards exceeds u32::MAX",
                    })),
                );
            }
        },
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": "shards must be a positive u32",
                })),
            );
        }
        None => compute_initial_shards(
            &config,
            u32::try_from(active_nodes.len()).unwrap_or(u32::MAX),
        ),
    };

    let ranges = compute_shard_ranges(shard_count, &active_nodes);
    let shards: Vec<crate::cluster_control::commands::ShardRecord> = ranges
        .iter()
        .map(|r| crate::cluster_control::commands::ShardRecord {
            shard_id: r.shard_id,
            range_start: r.range_start,
            range_end: r.range_end,
            leader_node: r.leader_node,
            members: r.members.clone(),
        })
        .collect();

    // PR #232: carry the full namespace fidelity through consensus so
    // the apply-hook registrar (live, restart log replay, snapshot
    // install) registers the creator's exact policy on every node —
    // not defaults.
    let fidelity = crate::cluster_control::NamespaceFidelity {
        read_only: false,
        versioning_enabled: false,
        compliance_tags,
        tier_policy,
        size_band_pools,
    };

    let id = kiseki_common::ids::NamespaceId(namespace_uuid(&namespace_id));
    let Ok(rights) = list_of_new_namespace(&state, tenant_id, id).await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "error": "what the tenant's admin set for a new namespace cannot be read now; \
                          nothing was made",
            })),
        );
    };
    let (shards_of_it, fidelity_of_it) = (shards.clone(), fidelity.clone());
    let cmd = if rights.is_some() {
        crate::cluster_control::ControlCommand::MakeNamespace {
            namespace_id: namespace_id.clone(),
            tenant_id,
            shards: shards_of_it,
            fidelity: fidelity_of_it,
            rights,
            name: None,
        }
    } else {
        crate::cluster_control::ControlCommand::CreateNamespace {
            namespace_id: namespace_id.clone(),
            tenant_id,
            shards: shards_of_it,
            fidelity: fidelity_of_it,
        }
    };

    // I-A7, route (a) (R1 rev 4): recorded before it is proposed.
    let recorder = control_recorder(&state);
    let leads =
        cluster_control_store.raft().current_leader().await == Some(state.node_info.node_id);
    let action = kiseki_control::control_audit::ControlAuditAction::CreateNamespace {
        namespace_id: namespace_id.clone(),
        tenant: tenant_id,
        shards: shards.len(),
        via: "admin topology route",
        tags: tags_in_words(&fidelity.compliance_tags),
    };
    let submitted =
        crate::control_audit::topology_change_audited(recorder, leads, ADMIN_ACTOR, action, {
            let control = Arc::clone(cluster_control_store);
            move || async move {
                let response = control.submit(cmd).await?;
                // Lost to a creation since the check above: not ours to
                // record as applied, or to answer 201 with our shard ids.
                crate::storage_admin::refused_by_control_plane("CreateNamespace", &response)
                    .map_err(|s| std::io::Error::other(s.message().to_owned()))?;
                Ok(response)
            }
        })
        .await;
    match submitted {
        Ok(resp) => {
            let n = match resp {
                crate::cluster_control::ControlResponse::NamespaceCreated { shard_count } => {
                    shard_count
                }
                _ => shard_count,
            };

            // Issue #93 + PR #232 review blocker: register the
            // namespace with the local gateway and emit the
            // `NamespaceCreate` delta. UNCONDITIONAL on the 201 path —
            // the control-plane submit's responder fires before the
            // apply hook dispatches, so the hook's registrar
            // (`GatewayNamespaceRegistrar`) can race this block and
            // register the namespace first. The old
            // `comps.namespace(ns_id).is_none()` guard then skipped
            // both the add AND the delta emit nondeterministically.
            // The 409 early-return above already dedupes repeat
            // creates, and `add_namespace` is an overwriting insert
            // carrying the same `fidelity` the hook registers — so
            // running unconditionally converges on the identical
            // record regardless of race ordering and makes the delta
            // emit deterministic.
            //
            // namespace_id at this layer is a String; the composition
            // store is keyed by `NamespaceId(Uuid)`. The CLI + bench
            // pass UUID strings; legacy non-UUID names just skip this
            // step (the older behavior — admin RPC stays usable for
            // non-UUID namespace identifiers without surfacing 5xx).
            if let (Some(comps), Some(log)) =
                (state.compositions.as_ref(), state.log_store.as_ref())
            {
                if let Ok(ns_uuid) = uuid::Uuid::parse_str(&namespace_id) {
                    let ns = fidelity.to_namespace(
                        kiseki_common::ids::NamespaceId(ns_uuid),
                        tenant_id,
                        kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
                    );
                    register_created_namespace_locally(comps.as_ref(), log.as_ref(), &ns).await;
                }
            }

            // GH #99/#101: the control-plane apply hook registers each
            // new shard's per-shard Raft group on every node, and each
            // shard's assigned `leader_node` initializes its membership
            // (`ShardStoreApplyHook::on_create_namespace`) so leadership
            // distributes across nodes. That initialization is
            // asynchronous, so before returning 201 we wait until every
            // shard has observed a leader — otherwise a client that
            // writes immediately after create races the per-shard
            // election and 5xx's with "leader unavailable". `submit` is
            // leader-only, so this node hosts a (follower) replica of
            // every shard and `shard_health` sees each leader once the
            // assigned leader's `AppendEntries` arrives. 30 s upper
            // bound matches `first_touch::WRITABLE_WAIT`.
            if let Some(log) = state.log_store.as_ref() {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                for s in &shards {
                    while std::time::Instant::now() < deadline {
                        if let Ok(info) = log.shard_health(s.shard_id).await {
                            if info.leader.is_some() {
                                break;
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }

            let shard_json: Vec<serde_json::Value> = shards
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "shard_id": s.shard_id.0.to_string(),
                        "range_start": encode_range_hex(&s.range_start),
                        "range_end": encode_range_hex(&s.range_end),
                        "leader_node": s.leader_node.0,
                    })
                })
                .collect();
            (
                StatusCode::CREATED,
                axum::Json(serde_json::json!({
                    "namespace_id": namespace_id,
                    "tenant_id": tenant_id.0.to_string(),
                    "shard_count": n,
                    "shards": shard_json,
                })),
            )
        }
        Err(e) => {
            let msg = e.to_string();
            // openraft returns `forward request to: NodeId(X)` when
            // this node isn't the leader. Translate so callers know
            // to retry against the leader.
            let code = if msg.contains("forward request to") {
                StatusCode::MISDIRECTED_REQUEST
            } else if msg.contains("already exists") {
                StatusCode::CONFLICT
            } else if msg.starts_with("audit log:") || msg.starts_with("an earlier action") {
                // Route (a): not recorded, so not attempted.
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (
                code,
                axum::Json(serde_json::json!({
                    "error": msg,
                })),
            )
        }
    }
}

/// Issue #93 + PR #232: register a freshly-created namespace with the
/// local gateway (full-fidelity, overwriting insert) and emit the
/// `NamespaceCreate` delta so followers' hydrators register it too.
///
/// Mirrors the steps the S3 first-touch path takes in
/// `mem_gateway::register_new_namespace`:
///   1. Add the namespace to the local composition store.
///      Unconditional overwrite: the apply-hook registrar
///      (`GatewayNamespaceRegistrar`) may have raced us here, but it
///      registers the same creation-time fidelity (carried in
///      `ControlCommand::CreateNamespace`), so the overwrite is
///      idempotent in content and deterministic in outcome.
///   2. Emit a `NamespaceCreate` delta on the bootstrap shard.
///
/// On delta-emit failure the local registration is KEPT (warn-only).
/// The historical rollback ("stealth single-node namespace"
/// prevention) is obsolete: follower visibility no longer depends on
/// the delta — every node's control-plane apply hook registers the
/// namespace locally with full fidelity (PR #232). Rolling back here
/// could instead clobber the hook's valid registration and leave the
/// namespace unwritable on this node only.
pub(crate) async fn register_created_namespace_locally(
    comps: &kiseki_composition::composition::CompositionStore,
    log: &(dyn kiseki_log::LogOps + Send + Sync),
    ns: &kiseki_composition::namespace::Namespace,
) {
    comps.add_namespace(ns.clone());
    if let Err(e) =
        kiseki_composition::log_bridge::emit_namespace_create(log, ns.shard_id, ns.tenant_id, ns)
            .await
    {
        tracing::warn!(
            namespace_id = %ns.id.0,
            error = %e,
            "admin namespace-create: NamespaceCreate delta emit failed — local \
             registration kept (followers recover via the control-plane apply hook)",
        );
    }
}

/// Encode a 32-byte hashed-key bound as a `0x`-prefixed lowercase
/// hex string. Mirrors `api::encode_hex_prefixed` (kept inline here
/// because that helper is private to api.rs and the contract — wire
/// shape per ADR-008 rev 2 — must stay aligned across both routes).
fn encode_range_hex(bytes: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(2 + 64);
    s.push_str("0x");
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Who the admin routes' records name: they share one credential.
const ADMIN_ACTOR: &str = "cluster-admin";

type AdminReply = (axum::http::StatusCode, axum::Json<serde_json::Value>);

/// This node's recorder of control-plane actions, if it has an audit log.
fn control_recorder(
    state: &UiState,
) -> Option<Arc<dyn kiseki_control::control_audit::ControlAuditRecorder>> {
    state.audit.as_ref().map(|a| {
        Arc::new(crate::control_audit::ControlAuditLog::new(
            Arc::clone(a),
            state.node_info.node_id,
        )) as Arc<dyn kiseki_control::control_audit::ControlAuditRecorder>
    })
}

/// Run an admin route's change under audit (I-A7, route (a)): recorded
/// first; refused with 503 if it cannot be, also when this node has no
/// audit log.
async fn admin_change_audited<T, F, Fut>(
    state: &UiState,
    action: kiseki_control::control_audit::ControlAuditAction,
    change: F,
) -> Result<T, AdminReply>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, tonic::Status>> + Send + 'static,
{
    use axum::http::StatusCode;
    let done = match control_recorder(state) {
        Some(r) => {
            kiseki_control::control_audit::audited(r, ADMIN_ACTOR.to_owned(), action, change).await
        }
        None => Err(tonic::Status::unavailable(
            "refused: this node has no audit log to record it (I-A7)",
        )),
    };
    done.map_err(|e| {
        let code = match e.code() {
            tonic::Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            tonic::Code::NotFound => StatusCode::NOT_FOUND,
            tonic::Code::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
            tonic::Code::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::CONFLICT,
        };
        (code, axum::Json(serde_json::json!({"error": e.message()})))
    })
}

/// Change a namespace's placement policy under audit, in its tenant's
/// trail: replicate the edited record to its shard, then keep it here.
/// `edit` sees this node's record as it is when its turn comes. That record
/// can be older than the last change: the hydrator overwrites it as it
/// catches up, so a change made meanwhile can drop an earlier one.
async fn change_namespace_policy(
    state: &UiState,
    ns: &kiseki_composition::namespace::Namespace,
    change: String,
    edit: impl FnOnce(&mut kiseki_composition::namespace::Namespace) + Send + 'static,
) -> Result<kiseki_composition::namespace::Namespace, AdminReply> {
    let (Some(comps), Some(log)) = (state.compositions.clone(), state.log_store.clone()) else {
        return Err((
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "composition store / log not wired"})),
        ));
    };
    let ns_id = ns.id;
    let action = kiseki_control::control_audit::ControlAuditAction::SetNamespacePolicy {
        namespace_id: ns_id.0.to_string(),
        tenant: ns.tenant_id,
        change,
    };
    admin_change_audited(state, action, move || async move {
        let mut ns = comps
            .namespace(ns_id)
            .ok_or_else(|| tonic::Status::not_found("namespace not registered on this node"))?;
        edit(&mut ns);
        kiseki_composition::log_bridge::emit_namespace_create(
            log.as_ref(),
            ns.shard_id,
            ns.tenant_id,
            &ns,
        )
        .await
        .map_err(|e| tonic::Status::unavailable(format!("failed to replicate the change: {e}")))?;
        comps.add_namespace(ns.clone());
        Ok(ns)
    })
    .await
}

/// An organization, project, workload or namespace the admin routes create: the
/// record names its id and the policy it starts with.
fn tenancy_creation(
    rpc: &'static str,
    id: &str,
    org_id: &str,
    policy: &str,
) -> kiseki_control::control_audit::ControlAuditAction {
    kiseki_control::control_audit::ControlAuditAction::CreateTenancy {
        rpc,
        id: id.to_owned(),
        tenant: uuid::Uuid::parse_str(org_id)
            .ok()
            .map(kiseki_common::ids::OrgId),
        policy: format!("{policy}no compliance tags, zero quota, via admin route"),
    }
}

/// ADR-024 2026-05-31 amendment §"three-tier durability" —
/// `POST /admin/topology/namespaces/{namespace_id}/size-band-pools`
///
/// Body JSON shape (any subset of fields):
/// ```json
/// { "inline": "<pool>", "replicated": "<pool>", "ec": "<pool>" }
/// ```
/// An empty-string value clears that band back to the cluster default.
/// A missing field leaves that band's selector unchanged and out of the
/// answer; a body that names no band is refused. Effects:
/// 1. Record the change in the tenant's audit trail (I-A7); 503 and no
///    change if it cannot be.
/// 2. Emit a `NamespaceCreate` delta on the namespace's shard so
///    followers' hydrators replace their in-memory copy (the hydrator
///    treats a `NamespaceCreate` for a known id as an upsert, see
///    `hydrator.rs::namespace_inserts`).
/// 3. Update the namespace record in this node's `CompositionStore`.
///
/// Idempotent: posting the same body twice is a no-op. 404 if the
/// namespace is unknown; 503 if the composition store isn't wired
/// (degenerate single-node test setup).
async fn api_set_namespace_size_band_pools(
    State(state): State<UiState>,
    axum::extract::Path(namespace_id): axum::extract::Path<String>,
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    let (Some(comps), Some(_)) = (state.compositions.as_ref(), state.log_store.as_ref()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "error": "composition store / log not wired",
            })),
        );
    };
    let Ok(ns_uuid) = uuid::Uuid::parse_str(&namespace_id) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "namespace_id must be a UUID",
            })),
        );
    };
    let ns_id = kiseki_common::ids::NamespaceId(ns_uuid);
    let Some(ns) = comps.namespace(ns_id) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({
                "error": "namespace not registered on this node",
            })),
        );
    };

    let parsed: serde_json::Value = if body.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": format!("invalid JSON body: {e}"),
                    })),
                );
            }
        }
    };

    // Per-band update: present + non-empty → set, present + empty → clear,
    // absent → leave alone. The CLI maps the `default` sentinel to empty.
    let band = |key: &str| parsed.get(key).and_then(serde_json::Value::as_str);
    let names = ["inline", "replicated", "ec"];
    let bands = names.map(|k| band(k).map(str::to_owned));
    // The bands left alone are the tenant's configuration: this is a change,
    // not a way to read them (I-T4).
    if bands.iter().all(Option::is_none) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "name at least one band to change: inline, replicated, ec",
            })),
        );
    }
    let set: serde_json::Map<String, serde_json::Value> = names
        .into_iter()
        .zip(&bands)
        .filter_map(|(k, v)| {
            let v = v.as_ref()?;
            Some((
                k.to_owned(),
                serde_json::json!((!v.is_empty()).then_some(v)),
            ))
        })
        .collect();
    let change = format!(
        "size-band pools (inline, replicated, ec; None = unchanged, empty = default) {bands:?}"
    );
    let edited = change_namespace_policy(&state, &ns, change, move |ns| {
        let [inline, replicated, ec] = bands;
        let pools = &mut ns.size_band_pools;
        for (slot, new) in [
            (&mut pools.inline, inline),
            (&mut pools.replicated, replicated),
            (&mut pools.ec, ec),
        ] {
            if let Some(v) = new {
                *slot = (!v.is_empty()).then_some(v);
            }
        }
    })
    .await;
    if let Err(refused) = edited {
        return refused;
    }
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "namespace_id": namespace_id,
            "size_band_pools": set,
        })),
    )
}

/// A field of a namespace-create request that the route does not know.
fn unknown_field(body: &serde_json::Value) -> Option<&String> {
    const KNOWN: [&str; 6] = [
        "namespace_id",
        "tenant_id",
        "shards",
        "tier_policy",
        "size_band_pools",
        "compliance_tags",
    ];
    let mut fields = body.as_object()?.keys();
    fields.find(|f| !KNOWN.contains(&f.as_str()))
}

/// The `compliance_tags` of a create request (I-K9): `hipaa`, `gdpr`,
/// `revfadp`. Any other is refused: ignored, it would leave the caller
/// believing that it applies.
fn parsed_tags(
    body: &serde_json::Value,
) -> Result<Vec<kiseki_composition::namespace::ComplianceTag>, AdminReply> {
    use kiseki_composition::namespace::ComplianceTag as Tag;
    let refuse = |why: String| {
        Err((
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": why })),
        ))
    };
    let tags = match body.get("compliance_tags") {
        None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
        Some(serde_json::Value::Array(tags)) => tags,
        Some(_) => return refuse("compliance_tags must be an array of names".to_owned()),
    };
    let mut parsed = Vec::with_capacity(tags.len());
    for tag in tags {
        match tag.as_str().unwrap_or_default() {
            "hipaa" => parsed.push(Tag::Hipaa),
            "gdpr" => parsed.push(Tag::Gdpr),
            "revfadp" => parsed.push(Tag::RevFadp),
            _ => {
                return refuse(format!(
                    "compliance_tags: {tag} is not one of hipaa, gdpr, revfadp"
                ))
            }
        }
    }
    Ok(parsed)
}

/// The tags a namespace starts with, for its creation's audit record.
fn tags_in_words(tags: &[kiseki_composition::namespace::ComplianceTag]) -> String {
    if tags.is_empty() {
        "no compliance tags".to_owned()
    } else {
        format!("compliance tags {tags:?}")
    }
}

/// `POST /admin/topology/namespaces/{namespace_id}/read-staleness` (I-CS2)
///
/// Body: `{ "max_age_ms": N }`, or `null` for the default. Reads of the
/// namespace's objects are then at most this old, or as old as its compliance
/// tags allow if that is less (I-K9). Only the control-plane leader takes it
/// (421 elsewhere). A read that began on the former preference is answered on
/// it; every node follows the new one within the former bound.
async fn api_set_namespace_read_staleness(
    State(state): State<UiState>,
    axum::extract::Path(namespace_id): axum::extract::Path<String>,
    body: String,
) -> AdminReply {
    use axum::http::StatusCode;
    let refuse =
        |code: StatusCode, why: String| (code, axum::Json(serde_json::json!({"error": why})));
    let (Some(control), Some(comps)) = (
        state.cluster_control_store.clone(),
        state.compositions.as_ref(),
    ) else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this node has no control plane to keep the preference in".into(),
        );
    };
    let id = namespace_uuid(&namespace_id);
    let asked = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("max_age_ms").cloned());
    let max_age_ms = match asked {
        Some(serde_json::Value::Null) => None,
        Some(v) if v.as_u64().is_some_and(|ms| STALENESS_MS.contains(&ms)) => v.as_u64(),
        _ => {
            return refuse(
                StatusCode::BAD_REQUEST,
                format!(
                    "max_age_ms must be {} to {}, or null for the default",
                    STALENESS_MS.start(),
                    STALENESS_MS.end()
                ),
            )
        }
    };
    let Some(ns) = comps.namespace(kiseki_common::ids::NamespaceId(id)) else {
        return refuse(
            StatusCode::NOT_FOUND,
            "namespace not registered on this node".into(),
        );
    };
    if control.raft().current_leader().await != Some(state.node_info.node_id) {
        return refuse(
            StatusCode::MISDIRECTED_REQUEST,
            crate::control_audit::NOT_LEADER.to_owned(),
        );
    }
    let action = kiseki_control::control_audit::ControlAuditAction::SetNamespacePolicy {
        namespace_id: id.to_string(),
        tenant: ns.tenant_id,
        change: max_age_ms.map_or_else(
            || "read staleness default".to_owned(),
            |ms| format!("read staleness {ms} ms"),
        ),
    };
    let cmd = crate::cluster_control::ControlCommand::SetReadStaleness {
        namespace_id: id.to_string(),
        max_age_ms,
    };
    let set = admin_change_audited(&state, action, move || async move {
        control
            .submit(cmd)
            .await
            .map_err(|e| tonic::Status::unavailable(format!("not confirmed: {e}")))
    })
    .await;
    match set {
        Ok(_) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "namespace_id": id.to_string(),
                "max_age_ms": max_age_ms,
            })),
        ),
        Err(refused) => refused,
    }
}

/// What a read-staleness preference may be. Below the first a read could
/// miss it by its own duration; the log's pruning counts on the second.
const STALENESS_MS: std::ops::RangeInclusive<u64> =
    kiseki_gateway::mem_gateway::MIN_READ_STALENESS_MS..=10_000;

/// ADR-045 §D3 + ADR-024 amendment cross-ref —
/// `POST /admin/topology/namespaces/{namespace_id}/tier-policy`
///
/// Body: `{ "tier_policy": [ { "tier": "...", "quota_bytes": N } ... ] }`.
/// An empty array clears the policy back to "fastest-fit". Same
/// replication path as `api_set_namespace_size_band_pools`.
async fn api_set_namespace_tier_policy(
    State(state): State<UiState>,
    axum::extract::Path(namespace_id): axum::extract::Path<String>,
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    let (Some(comps), Some(_)) = (state.compositions.as_ref(), state.log_store.as_ref()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "error": "composition store / log not wired",
            })),
        );
    };
    let Ok(ns_uuid) = uuid::Uuid::parse_str(&namespace_id) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "namespace_id must be a UUID",
            })),
        );
    };
    let ns_id = kiseki_common::ids::NamespaceId(ns_uuid);
    let Some(ns) = comps.namespace(ns_id) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({
                "error": "namespace not registered on this node",
            })),
        );
    };

    let parsed: serde_json::Value = if body.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": format!("invalid JSON body: {e}"),
                    })),
                );
            }
        }
    };

    let tier_policy: Vec<kiseki_composition::namespace::TierQuota> = parsed
        .get("tier_policy")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let tier = e.get("tier")?.as_str()?.to_owned();
                    let quota_bytes = e
                        .get("quota_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    Some(kiseki_composition::namespace::TierQuota { tier, quota_bytes })
                })
                .collect()
        })
        .unwrap_or_default();

    let change = format!("tier policy {tier_policy:?}");
    let edited = change_namespace_policy(&state, &ns, change, move |ns| {
        ns.tier_policy = tier_policy;
    })
    .await;
    let ns = match edited {
        Ok(ns) => ns,
        Err(refused) => return refused,
    };
    let tiers_json: Vec<_> = ns
        .tier_policy
        .iter()
        .map(|t| {
            serde_json::json!({
                "tier": t.tier,
                "quota_bytes": t.quota_bytes,
            })
        })
        .collect();
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "namespace_id": namespace_id,
            "tier_policy": tiers_json,
        })),
    )
}

async fn api_topology_forwarding(State(state): State<UiState>) -> impl IntoResponse {
    let metrics_text = (state.metrics_encode)();
    let stale = parse_counter_with_labels(
        &metrics_text,
        "kiseki_native_topology_stale_leader_redirects_total",
        &["protocol"],
    );
    axum::Json(serde_json::json!({
        "node_id": state.node_info.node_id,
        "stale_leader_redirects": stale.iter().map(sample_to_json).collect::<Vec<_>>(),
    }))
}

async fn fragment_topology_shards(State(state): State<UiState>) -> Html<String> {
    use std::fmt::Write;
    let shards = super::api::build_shards_for_test(&state).await;
    let mut html = String::from(
        "<table><thead><tr><th>Shard</th><th>Namespace</th><th>Leader</th><th>Range</th></tr></thead><tbody>",
    );
    if shards.is_empty() {
        html.push_str(
            "<tr><td colspan=\"4\" style=\"color:var(--dim)\">No shards reported (single-node deploy or cold start)</td></tr>",
        );
    } else {
        for s in &shards {
            let _ = write!(
                html,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}…{}</td></tr>",
                short_id(&s.shard_id),
                html_escape(&s.namespace_id),
                s.leader_id
                    .map(|id| format!(
                        "{}@{}",
                        id,
                        s.leader_data_addr.clone().unwrap_or_else(|| "?".into())
                    ))
                    .unwrap_or_else(|| "none".into()),
                short_hex(&s.range_start),
                short_hex(&s.range_end),
            );
        }
    }
    html.push_str("</tbody></table>");
    Html(html)
}

async fn fragment_topology_forwarding(State(state): State<UiState>) -> Html<String> {
    use std::fmt::Write;
    let metrics_text = (state.metrics_encode)();
    let stale = parse_counter_with_labels(
        &metrics_text,
        "kiseki_native_topology_stale_leader_redirects_total",
        &["protocol"],
    );
    let mut html = String::new();
    let _ = write!(
        html,
        "<div class=\"chart-box\"><h3>Stale-Leader Redirects</h3><table><thead><tr><th>Protocol</th><th>Count</th></tr></thead><tbody>",
    );
    if stale.is_empty() {
        let _ = write!(
            html,
            "<tr><td colspan=\"2\" style=\"color:var(--dim)\">No redirects yet</td></tr>",
        );
    } else {
        for row in &stale {
            let _ = write!(
                html,
                "<tr><td>{}</td><td>{}</td></tr>",
                row.labels
                    .get("protocol")
                    .map(String::as_str)
                    .unwrap_or("?"),
                row.value as u64,
            );
        }
    }
    html.push_str("</tbody></table></div>");

    Html(html)
}

// ---------------------------------------------------------------------------
// Pools
// ---------------------------------------------------------------------------

/// Parse a JSON body into a `Value` (empty body → empty object).
fn parse_json_body(
    body: &str,
) -> Result<serde_json::Value, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    if body.trim().is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    serde_json::from_str(body).map_err(|e| {
        (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": format!("invalid JSON body: {e}") })),
        )
    })
}

/// `GET /admin/storage/devices?pool=<name>` — `StorageAdminService.ListDevices`.
async fn api_list_devices(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    let pool_name = q.get("pool").cloned().unwrap_or_default();
    match client
        .list_devices(kiseki_proto::v1::ListDevicesRequest { pool_name })
        .await
    {
        Ok(resp) => {
            let devices: Vec<serde_json::Value> = resp
                .into_inner()
                .devices
                .into_iter()
                .map(|d| {
                    serde_json::json!({
                        "device_id": d.device_id,
                        "pool_name": d.pool_name,
                        "device_class": d.device_class,
                        "capacity_bytes": d.capacity_bytes,
                        "used_bytes": d.used_bytes,
                        "online": d.online,
                        "evacuating": d.evacuating,
                        "evacuation_pct": d.evacuation_pct,
                    })
                })
                .collect();
            (
                StatusCode::OK,
                axum::Json(serde_json::json!({ "devices": devices })),
            )
        }
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `POST /admin/storage/devices/add` — `StorageAdminService.AddDevice`.
/// Body: `{"pool_name","device_id","capacity_bytes"?,"device_class"?}`.
async fn api_add_device(body: String) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let parsed = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let pool_name = parsed
        .get("pool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let device_id = parsed
        .get("device_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if pool_name.is_empty() || device_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": "pool_name and device_id are required" })),
        );
    }
    let capacity_bytes = parsed
        .get("capacity_bytes")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let device_class = parsed
        .get("device_class")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .add_device(kiseki_proto::v1::AddDeviceRequest {
            pool_name: pool_name.clone(),
            device_id: device_id.clone(),
            capacity_bytes,
            device_class,
        })
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "pool_name": pool_name,
                "device_id": device_id,
                "committed_at_log_index": resp.into_inner().committed_at_log_index,
            })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `POST /admin/storage/devices/remove` — `StorageAdminService.RemoveDevice`.
async fn api_remove_device(
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let parsed = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let device_id = parsed
        .get("device_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if device_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": "device_id is required" })),
        );
    }
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .remove_device(kiseki_proto::v1::RemoveDeviceRequest {
            device_id: device_id.clone(),
        })
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "device_id": device_id,
                "committed_at_log_index": resp.into_inner().committed_at_log_index,
            })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `POST /admin/storage/devices/evacuate` — `StorageAdminService.EvacuateDevice`.
async fn api_evacuate_device(
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let parsed = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let device_id = parsed
        .get("device_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if device_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": "device_id is required" })),
        );
    }
    let throughput_mb_s = parsed
        .get("throughput_mb_s")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .evacuate_device(kiseki_proto::v1::EvacuateDeviceRequest {
            device_id: device_id.clone(),
            throughput_mb_s,
        })
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({ "device_id": device_id, "evacuating": true })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `GET /admin/storage/pools` — `StorageAdminService.ListPools`. ADR-024
/// amendment surface; returns a JSON list with each pool's role,
/// durability, device class, capacity, and the size-band thresholds.
async fn api_list_pools_admin() -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .list_pools(kiseki_proto::v1::ListPoolsRequest {})
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "pools": resp.into_inner().pools.iter().map(pool_info_to_json).collect::<Vec<_>>(),
            })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `GET /admin/storage/pools/{pool}` — `StorageAdminService.GetPool`.
async fn api_describe_pool(
    axum::extract::Path(pool): axum::extract::Path<String>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .get_pool(kiseki_proto::v1::GetPoolRequest {
            pool_name: pool.clone(),
        })
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            axum::Json(pool_info_to_json(&resp.into_inner())),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `POST /admin/storage/pools/create` — `StorageAdminService.CreatePool`.
/// Body: `{"pool_name", "role", "device_class", "durability_kind",
/// "replication_copies"?, "ec_data_shards"?, "ec_parity_shards"?,
/// "initial_capacity_bytes"?, "inline_threshold_bytes"?,
/// "replication_ceiling_bytes"?}`.
async fn api_create_pool(body: String) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let parsed = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let pool_name = parsed
        .get("pool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if pool_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": "pool_name is required" })),
        );
    }
    let role = parsed
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let device_class = parsed
        .get("device_class")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let durability_kind = parsed
        .get("durability_kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if durability_kind.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": "durability_kind is required (replication|erasure_coding|inline)",
            })),
        );
    }
    let json_u32 = |k: &str| -> u32 {
        parsed
            .get(k)
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    };
    let json_u64 = |k: &str| -> u64 {
        parsed
            .get(k)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .create_pool(kiseki_proto::v1::CreatePoolRequest {
            pool_name: pool_name.clone(),
            device_class,
            durability_kind,
            replication_copies: json_u32("replication_copies"),
            ec_data_shards: json_u32("ec_data_shards"),
            ec_parity_shards: json_u32("ec_parity_shards"),
            initial_capacity_bytes: json_u64("initial_capacity_bytes"),
            role,
            inline_threshold_bytes: json_u64("inline_threshold_bytes"),
            replication_ceiling_bytes: json_u64("replication_ceiling_bytes"),
            requires_migration: parsed
                .get("requires_migration")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        })
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "pool_name": pool_name,
                "committed_at_log_index": resp.into_inner().committed_at_log_index,
            })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// Convert a `PoolInfo` proto into a JSON object surfaceable by the
/// admin CLI's `pool list` / `pool describe`.
fn pool_info_to_json(info: &kiseki_proto::v1::PoolInfo) -> serde_json::Value {
    serde_json::json!({
        "name": info.pool_name,
        "role": info.role,
        "durability_kind": info.durability_kind,
        "replication_copies": info.replication_copies,
        "ec_data_shards": info.ec_data_shards,
        "ec_parity_shards": info.ec_parity_shards,
        "capacity_bytes": info.capacity_bytes,
        "used_bytes": info.used_bytes,
        "device_count": info.device_count,
        "warning_threshold_pct": info.warning_threshold_pct,
        "critical_threshold_pct": info.critical_threshold_pct,
        "readonly_threshold_pct": info.readonly_threshold_pct,
        "target_fill_pct": info.target_fill_pct,
        "inline_threshold_bytes": info.inline_threshold_bytes,
        "replication_ceiling_bytes": info.replication_ceiling_bytes,
    })
}

/// `POST /admin/storage/pools/rebalance` — `StorageAdminService.RebalancePool`.
async fn api_rebalance_pool(
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let parsed = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let pool_name = parsed
        .get("pool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if pool_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": "pool_name is required" })),
        );
    }
    let throughput_mb_s = parsed
        .get("throughput_mb_s")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .rebalance_pool(kiseki_proto::v1::RebalancePoolRequest {
            pool_name: pool_name.clone(),
            throughput_mb_s,
        })
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "pool_name": pool_name,
                "rebalance_id": resp.into_inner().rebalance_id,
            })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// `POST /admin/storage/pools/thresholds` — `StorageAdminService.SetPoolThresholds`.
async fn api_set_pool_thresholds(
    body: String,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
    let parsed = match parse_json_body(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let pool_name = parsed
        .get("pool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if pool_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": "pool_name is required" })),
        );
    }
    let u32f = |k: &str| -> u32 {
        u32::try_from(
            parsed
                .get(k)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap_or(0)
    };
    let channel = match dial_local_storage_admin().await {
        Ok(ch) => ch,
        Err(err) => return err,
    };
    let mut client = StorageAdminServiceClient::new(channel);
    match client
        .set_pool_thresholds(kiseki_proto::v1::SetPoolThresholdsRequest {
            pool_name: pool_name.clone(),
            warning_threshold_pct: u32f("warning_pct"),
            critical_threshold_pct: u32f("critical_pct"),
            readonly_threshold_pct: u32f("readonly_pct"),
            target_fill_pct: u32f("target_fill_pct"),
        })
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({ "pool_name": pool_name, "updated": true })),
        ),
        Err(status) => (
            grpc_status_to_http(&status),
            axum::Json(serde_json::json!({ "error": status.message() })),
        ),
    }
}

/// ADR-030 2026-05-31 amendment §"admin-driven metadata device role" —
/// `GET /admin/storage/cluster-capacity`
///
/// Aggregates per-node metadata-capacity gauges
/// (`kiseki_node_metadata_capacity_bytes{kind=...}`) across every
/// healthy peer the metrics aggregator has scraped. Returns a JSON
/// payload with:
///   - `nodes[]`: per-node breakdown (node_id, total/used/soft/hard,
///     media_type, per-node `max_files_estimate`).
///   - `aggregate`: cluster sums + the headline
///     `cluster_max_files_estimate`
///     (= `Σ soft_limit / PER_FILE_METADATA_FOOTPRINT_BYTES`,
///     `docs/performance/capacity-planning.md`).
async fn api_cluster_metadata_capacity(
    State(state): State<UiState>,
) -> axum::Json<serde_json::Value> {
    let snapshots = state.aggregator.all_snapshots().await;

    // Per-node rows. We accept whatever the aggregator has cached;
    // unreachable peers degrade to `healthy = false` with zeros.
    let mut nodes_json = Vec::with_capacity(snapshots.len());
    let mut sum_total: u64 = 0;
    let mut sum_used: u64 = 0;
    let mut sum_soft: u64 = 0;
    let mut sum_hard: u64 = 0;
    let mut sum_budget: u64 = 0;
    let mut healthy_nodes: u64 = 0;
    let footprint = crate::system_disk::PER_FILE_METADATA_FOOTPRINT_BYTES;
    for s in &snapshots {
        let cap_rows = parse_gauge_with_labels(
            &s.metrics_text,
            "kiseki_node_metadata_capacity_bytes",
            &["kind"],
        );
        let mut total = 0u64;
        let mut used = 0u64;
        let mut soft = 0u64;
        let mut hard = 0u64;
        let mut budget = 0u64;
        for row in &cap_rows {
            let kind = row.labels.get("kind").map(String::as_str).unwrap_or("");
            // Saturating cast: prom samples are f64; any value beyond
            // u64::MAX clamps rather than overflowing into nonsense.
            let v = row.value.max(0.0) as u64;
            match kind {
                "total" => total = v,
                "used" => used = v,
                "soft_limit" => soft = v,
                "hard_limit" => hard = v,
                "small_file_budget" => budget = v,
                _ => {}
            }
        }
        let media_rows = parse_gauge_with_labels(
            &s.metrics_text,
            "kiseki_node_metadata_media_type",
            &["kind"],
        );
        let media_type = media_rows
            .iter()
            .find(|r| (r.value - 1.0).abs() < f64::EPSILON)
            .and_then(|r| r.labels.get("kind").cloned())
            .unwrap_or_else(|| "unknown".to_owned());

        let node_max_files = soft.saturating_div(footprint.max(1));
        let used_pct = if total > 0 {
            (used as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        let breach = if hard > 0 && used >= hard {
            "hard"
        } else if soft > 0 && used >= soft {
            "soft"
        } else {
            "ok"
        };
        if s.healthy {
            healthy_nodes += 1;
            sum_total = sum_total.saturating_add(total);
            sum_used = sum_used.saturating_add(used);
            sum_soft = sum_soft.saturating_add(soft);
            sum_hard = sum_hard.saturating_add(hard);
            sum_budget = sum_budget.saturating_add(budget);
        }
        nodes_json.push(serde_json::json!({
            "node_id": s.node_id,
            "address": s.address,
            "healthy": s.healthy,
            "media_type": media_type,
            "total_bytes": total,
            "used_bytes": used,
            "soft_limit_bytes": soft,
            "hard_limit_bytes": hard,
            "small_file_budget_bytes": budget,
            "used_pct": format!("{used_pct:.1}"),
            "max_files_estimate": node_max_files,
            "breach": breach,
        }));
    }
    let cluster_max_files = sum_soft.saturating_div(footprint.max(1));
    let aggregate = serde_json::json!({
        "healthy_nodes": healthy_nodes,
        "total_nodes": snapshots.len(),
        "total_bytes": sum_total,
        "used_bytes": sum_used,
        "soft_limit_bytes": sum_soft,
        "hard_limit_bytes": sum_hard,
        "small_file_budget_bytes": sum_budget,
        "cluster_max_files_estimate": cluster_max_files,
        "per_file_metadata_footprint_bytes": footprint,
    });
    axum::Json(serde_json::json!({
        "nodes": nodes_json,
        "aggregate": aggregate,
    }))
}

/// ADR-048 §"Backpressure" — surface the per-pool compactor backlog
/// gauges so operators can see whether the slab-EC migrator is
/// keeping up. Returns the parsed
/// `kiseki_compactor_backlog_seconds{pool=...}` rows from the local
/// node's `/metrics`.
async fn api_compactor_backlog(State(state): State<UiState>) -> axum::Json<serde_json::Value> {
    let metrics_text = (state.metrics_encode)();
    let rows =
        parse_gauge_with_labels(&metrics_text, "kiseki_compactor_backlog_seconds", &["pool"]);
    let pools: Vec<_> = rows
        .iter()
        .map(|r| {
            let pool = r
                .labels
                .get("pool")
                .cloned()
                .unwrap_or_else(|| "default".into());
            let age_s = r.value.max(0.0) as i64;
            serde_json::json!({
                "pool": pool,
                "backlog_seconds": age_s,
                // ADR-048 §"Backpressure" defaults — 30 s soft, 60 s hard.
                "soft_breach": age_s >= 30,
                "hard_breach": age_s >= 60,
            })
        })
        .collect();
    axum::Json(serde_json::json!({
        "pools": pools,
    }))
}

async fn api_pools(State(state): State<UiState>) -> impl IntoResponse {
    let metrics_text = (state.metrics_encode)();
    let total =
        parse_gauge_with_labels(&metrics_text, "kiseki_pool_capacity_total_bytes", &["pool"]);
    let used = parse_gauge_with_labels(&metrics_text, "kiseki_pool_capacity_used_bytes", &["pool"]);

    let mut by_pool: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for row in &total {
        let pool = row
            .labels
            .get("pool")
            .cloned()
            .unwrap_or_else(|| "default".into());
        by_pool.entry(pool).or_default().0 = row.value as u64;
    }
    for row in &used {
        let pool = row
            .labels
            .get("pool")
            .cloned()
            .unwrap_or_else(|| "default".into());
        by_pool.entry(pool).or_default().1 = row.value as u64;
    }

    let pools: Vec<_> = by_pool
        .into_iter()
        .map(|(name, (total, used))| {
            let free = total.saturating_sub(used);
            let used_pct = if total > 0 {
                (used as f64 / total as f64) * 100.0
            } else {
                0.0
            };
            serde_json::json!({
                "name": name,
                "total_bytes": total,
                "used_bytes": used,
                "free_bytes": free,
                "used_pct": format!("{used_pct:.1}"),
            })
        })
        .collect();

    // D2: per-device gauges with labels {pool, device_id, kind}.
    // Operators read this to spot one struggling device inside a
    // healthy pool. Empty when no device-level metric has been
    // populated yet (single-node bring-up, in-memory backend).
    let device_rows = build_per_device_rows(&metrics_text);
    let devices: Vec<_> = device_rows
        .iter()
        .map(|d| {
            let used_pct = if d.total_bytes > 0 {
                (d.used_bytes as f64 / d.total_bytes as f64) * 100.0
            } else {
                0.0
            };
            serde_json::json!({
                "pool": d.pool,
                "device_id": d.device_id,
                "total_bytes": d.total_bytes,
                "used_bytes": d.used_bytes,
                "free_bytes": d.free_bytes,
                "used_pct": format!("{used_pct:.1}"),
                "read_errors": d.read_errors,
                "write_errors": d.write_errors,
            })
        })
        .collect();

    axum::Json(serde_json::json!({
        "pools": pools,
        "devices": devices,
    }))
}

async fn fragment_pools_table(State(state): State<UiState>) -> Html<String> {
    use std::fmt::Write;
    let metrics_text = (state.metrics_encode)();
    let total =
        parse_gauge_with_labels(&metrics_text, "kiseki_pool_capacity_total_bytes", &["pool"]);
    let used = parse_gauge_with_labels(&metrics_text, "kiseki_pool_capacity_used_bytes", &["pool"]);

    let mut by_pool: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for row in &total {
        let pool = row
            .labels
            .get("pool")
            .cloned()
            .unwrap_or_else(|| "default".into());
        by_pool.entry(pool).or_default().0 = row.value as u64;
    }
    for row in &used {
        let pool = row
            .labels
            .get("pool")
            .cloned()
            .unwrap_or_else(|| "default".into());
        by_pool.entry(pool).or_default().1 = row.value as u64;
    }

    let mut html = String::from(
        "<table><thead><tr><th>Pool</th><th>Used</th><th>Total</th><th>Free</th><th>Used %</th></tr></thead><tbody>",
    );
    if by_pool.is_empty() {
        html.push_str(
            "<tr><td colspan=\"5\" style=\"color:var(--dim)\">No pools reported by this node yet</td></tr>",
        );
    } else {
        for (name, (t, u)) in &by_pool {
            let free = t.saturating_sub(*u);
            let used_pct = if *t > 0 {
                (*u as f64 / *t as f64) * 100.0
            } else {
                0.0
            };
            let _ = write!(
                html,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.1}%</td></tr>",
                html_escape(name),
                format_bytes(*u),
                format_bytes(*t),
                format_bytes(free),
                used_pct,
            );
        }
    }
    html.push_str("</tbody></table>");

    // D2 — per-device subtable. Reuses the same metrics scrape.
    let devices = build_per_device_rows(&metrics_text);
    let _ = write!(
        html,
        "<h4 style=\"margin-top:16px\">Devices</h4><table><thead><tr><th>Pool</th><th>Device</th><th>Used</th><th>Total</th><th>Free</th><th>Used %</th><th>R/W Errors</th></tr></thead><tbody>",
    );
    if devices.is_empty() {
        html.push_str(
            "<tr><td colspan=\"7\" style=\"color:var(--dim)\">No per-device gauges yet (FileBackedDevice publish pending)</td></tr>",
        );
    } else {
        for d in &devices {
            let used_pct = if d.total_bytes > 0 {
                (d.used_bytes as f64 / d.total_bytes as f64) * 100.0
            } else {
                0.0
            };
            let _ = write!(
                html,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.1}%</td><td>{} / {}</td></tr>",
                html_escape(&d.pool),
                html_escape(&d.device_id),
                format_bytes(d.used_bytes),
                format_bytes(d.total_bytes),
                format_bytes(d.free_bytes),
                used_pct,
                d.read_errors,
                d.write_errors,
            );
        }
    }
    html.push_str("</tbody></table>");

    Html(html)
}

// ---------------------------------------------------------------------------
// D2: per-device pool gauges
// ---------------------------------------------------------------------------

/// One row in the per-device pool capacity view. Aggregates the three
/// `kind=` labels into a single struct so callers don't have to do
/// the join themselves.
#[derive(Debug, Clone)]
struct DeviceRow {
    pool: String,
    device_id: String,
    total_bytes: u64,
    used_bytes: u64,
    free_bytes: u64,
    read_errors: u64,
    write_errors: u64,
}

/// Build per-device rows from a Prometheus exposition body.
///
/// Reads:
/// - `kiseki_pool_device_capacity_bytes{pool=,device_id=,kind=total|used|free}`
/// - `kiseki_pool_device_errors_total{device_id=,op=read|write}`
///
/// Devices missing a `kind=` sample default to 0 for that kind, and
/// `free` is derived from `total - used` when absent.
fn build_per_device_rows(metrics_text: &str) -> Vec<DeviceRow> {
    let cap = parse_gauge_with_labels(
        metrics_text,
        "kiseki_pool_device_capacity_bytes",
        &["pool", "device_id", "kind"],
    );
    let errs = parse_counter_with_labels(
        metrics_text,
        "kiseki_pool_device_errors_total",
        &["device_id", "op"],
    );
    // Aggregate by `device_id` (devices belong to exactly one pool).
    let mut acc: std::collections::BTreeMap<String, DeviceRow> = Default::default();
    for s in &cap {
        let device_id = s
            .labels
            .get("device_id")
            .cloned()
            .unwrap_or_else(|| "?".into());
        let pool = s
            .labels
            .get("pool")
            .cloned()
            .unwrap_or_else(|| "default".into());
        let kind = s.labels.get("kind").map(String::as_str).unwrap_or("total");
        let row = acc.entry(device_id.clone()).or_insert_with(|| DeviceRow {
            pool: pool.clone(),
            device_id: device_id.clone(),
            total_bytes: 0,
            used_bytes: 0,
            free_bytes: 0,
            read_errors: 0,
            write_errors: 0,
        });
        if row.pool.is_empty() {
            row.pool = pool;
        }
        let value = s.value as u64;
        match kind {
            "total" => row.total_bytes = value,
            "used" => row.used_bytes = value,
            "free" => row.free_bytes = value,
            _ => {}
        }
    }
    for s in &errs {
        let device_id = s
            .labels
            .get("device_id")
            .cloned()
            .unwrap_or_else(|| "?".into());
        let op = s.labels.get("op").map(String::as_str).unwrap_or("");
        if let Some(row) = acc.get_mut(&device_id) {
            match op {
                "read" => row.read_errors = s.value as u64,
                "write" => row.write_errors = s.value as u64,
                _ => {}
            }
        }
    }
    // Derive `free` when missing.
    for row in acc.values_mut() {
        if row.free_bytes == 0 && row.total_bytes >= row.used_bytes {
            row.free_bytes = row.total_bytes - row.used_bytes;
        }
    }
    acc.into_values().collect()
}

// ---------------------------------------------------------------------------
// Tenants
// ---------------------------------------------------------------------------

async fn api_list_orgs(State(state): State<UiState>) -> impl IntoResponse {
    let Some(store) = state.tenants.as_ref() else {
        return axum::Json(serde_json::json!({"orgs": [], "available": false}));
    };
    let orgs: Vec<_> = store
        .list_orgs()
        .into_iter()
        .map(|o| {
            serde_json::json!({
                "id": o.id,
                "name": o.name,
                "capacity_bytes": o.quota.capacity_bytes,
                "iops": o.quota.iops,
            })
        })
        .collect();
    axum::Json(serde_json::json!({"orgs": orgs, "available": true}))
}

#[derive(serde::Deserialize)]
// Ignored, a tag would seem to apply (I-K9).
#[serde(deny_unknown_fields)]
struct CreateOrgBody {
    name: String,
}

async fn api_create_org(
    State(state): State<UiState>,
    axum::Json(body): axum::Json<CreateOrgBody>,
) -> impl IntoResponse {
    let Some(store) = state.tenants.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "tenant store not wired on this node"})),
        );
    };
    let org_id = uuid::Uuid::new_v4().to_string();
    let org = kiseki_control::tenant::Organization {
        id: org_id.clone(),
        name: body.name,
        compliance_tags: vec![],
        // ADR-044: tenant orgs default to tenant-isolated dedup (secret
        // per-tenant HMAC chunk IDs). `CrossTenant` is reserved for
        // explicitly non-sensitive / system data.
        dedup_policy: kiseki_common::tenancy::DedupPolicy::TenantIsolated,
        quota: kiseki_common::tenancy::Quota {
            capacity_bytes: 0,
            iops: 0,
            metadata_ops_per_sec: 0,
        },
        compression_enabled: false,
    };
    let action = tenancy_creation(
        "CreateOrganization",
        &org_id,
        &org_id,
        "dedup TenantIsolated, ",
    );
    let store = Arc::clone(store);
    let created = admin_change_audited(&state, action, move || async move {
        store
            .create_org(org)
            .map_err(|e| tonic::Status::already_exists(e.to_string()))
    })
    .await;
    match created {
        Ok(()) => (
            axum::http::StatusCode::CREATED,
            axum::Json(serde_json::json!({"org_id": org_id})),
        ),
        Err(refused) => refused,
    }
}

/// D3: nested tenant CRUD — create a project under an existing org.
///
/// Body: `{"org_id": "...", "name": "..."}`.
/// Returns `201 {"project_id": "..."}` on success, `404` when the
/// parent org is missing, `409` on duplicate name, `503` when the
/// tenant store is not wired on this node.
#[derive(serde::Deserialize)]
// Ignored, a tag would seem to apply (I-K9).
#[serde(deny_unknown_fields)]
struct CreateProjectBody {
    org_id: String,
    name: String,
}

async fn api_create_project(
    State(state): State<UiState>,
    axum::Json(body): axum::Json<CreateProjectBody>,
) -> impl IntoResponse {
    let Some(store) = state.tenants.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "tenant store not wired on this node"})),
        );
    };
    if store.get_org(&body.org_id).is_err() {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({
                "error": format!("org {} not found", body.org_id),
            })),
        );
    }
    let project_id = uuid::Uuid::new_v4().to_string();
    let proj = kiseki_control::tenant::Project {
        id: project_id.clone(),
        org_id: body.org_id,
        name: body.name,
        compliance_tags: vec![],
        quota: kiseki_common::tenancy::Quota {
            capacity_bytes: 0,
            iops: 0,
            metadata_ops_per_sec: 0,
        },
    };
    let action = tenancy_creation("CreateProject", &project_id, &proj.org_id, "");
    let store = Arc::clone(store);
    let created = admin_change_audited(&state, action, move || async move {
        store
            .create_project(proj)
            .map_err(|e| tonic::Status::already_exists(e.to_string()))
    })
    .await;
    match created {
        Ok(()) => (
            axum::http::StatusCode::CREATED,
            axum::Json(serde_json::json!({"project_id": project_id})),
        ),
        Err(refused) => refused,
    }
}

#[derive(serde::Deserialize)]
// Ignored, a tag would seem to apply (I-K9).
#[serde(deny_unknown_fields)]
struct CreateWorkloadBody {
    project_id: String,
    name: String,
}

async fn api_create_workload(
    State(state): State<UiState>,
    axum::Json(body): axum::Json<CreateWorkloadBody>,
) -> impl IntoResponse {
    let Some(store) = state.tenants.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "tenant store not wired on this node"})),
        );
    };
    // Resolve org_id via the project lookup so the workload row is
    // fully populated (TenantStore::create_workload requires it).
    let Ok(project) = store.get_project(&body.project_id) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({
                "error": format!("project {} not found", body.project_id),
            })),
        );
    };
    let workload_id = uuid::Uuid::new_v4().to_string();
    let wl = kiseki_control::tenant::Workload {
        id: workload_id.clone(),
        org_id: project.org_id,
        project_id: body.project_id,
        name: body.name,
        quota: kiseki_common::tenancy::Quota {
            capacity_bytes: 0,
            iops: 0,
            metadata_ops_per_sec: 0,
        },
    };
    let action = tenancy_creation("CreateWorkload", &workload_id, &wl.org_id, "");
    let store = Arc::clone(store);
    let created = admin_change_audited(&state, action, move || async move {
        store
            .create_workload(wl)
            .map_err(|e| tonic::Status::already_exists(e.to_string()))
    })
    .await;
    match created {
        Ok(()) => (
            axum::http::StatusCode::CREATED,
            axum::Json(serde_json::json!({"workload_id": workload_id})),
        ),
        Err(refused) => refused,
    }
}

#[derive(serde::Deserialize)]
// Ignored, a tag would seem to apply (I-K9).
#[serde(deny_unknown_fields)]
struct CreateNamespaceBody {
    workload_id: String,
    name: String,
}

async fn api_create_namespace(
    State(state): State<UiState>,
    axum::Json(body): axum::Json<CreateNamespaceBody>,
) -> impl IntoResponse {
    let Some(tenants) = state.tenants.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "tenant store not wired"})),
        );
    };
    let Some(namespaces) = state.namespaces.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "namespace store not wired"})),
        );
    };
    let Ok(workload) = tenants.get_workload(&body.workload_id) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({
                "error": format!("workload {} not found", body.workload_id),
            })),
        );
    };
    let namespace_id = uuid::Uuid::new_v4().to_string();
    let _ = body.name; // namespace store does not persist a human name today
    let ns = kiseki_control::namespace::Namespace {
        id: namespace_id.clone(),
        org_id: workload.org_id,
        project_id: workload.project_id,
        shard_id: String::new(),
        compliance_tags: vec![],
        read_only: false,
    };
    let action = tenancy_creation("CreateNamespace", &namespace_id, &ns.org_id, "");
    let namespaces = Arc::clone(namespaces);
    let created = admin_change_audited(&state, action, move || async move {
        namespaces
            .create(ns)
            .map_err(|e| tonic::Status::already_exists(e.to_string()))
    })
    .await;
    match created {
        Ok(()) => (
            axum::http::StatusCode::CREATED,
            axum::Json(serde_json::json!({"namespace_id": namespace_id})),
        ),
        Err(refused) => refused,
    }
}

#[derive(serde::Deserialize)]
struct TenantDeleteBody {
    id: String,
}

async fn api_tenant_delete(
    State(_state): State<UiState>,
    axum::Json(body): axum::Json<TenantDeleteBody>,
) -> impl IntoResponse {
    // TenantStore / NamespaceStore don't expose `delete` today (the
    // gRPC ControlService is the source of truth for tenant lifecycle).
    // Surface a stable error contract so the CLI prints a clear
    // message; the gRPC path remains canonical until the HTTP delete
    // verb lands. Tracked in the 2026-05-15 follow-ups doc — this
    // endpoint exists so operators get a typed error instead of a
    // 404 on the route.
    (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        axum::Json(serde_json::json!({
            "status": "error",
            "message": format!(
                "tenant delete for id {} is not exposed over HTTP yet; \
                 use the gRPC ControlService (see docs/api/grpc.md)",
                body.id,
            ),
        })),
    )
}

async fn fragment_tenants_table(State(state): State<UiState>) -> Html<String> {
    use std::fmt::Write;
    let mut html = String::new();
    let _ = write!(
        html,
        "<div class=\"chart-box\"><h3>Organizations</h3><table><thead><tr><th>ID</th><th>Name</th><th>Capacity</th></tr></thead><tbody>",
    );
    if let Some(store) = state.tenants.as_ref() {
        let orgs = store.list_orgs();
        if orgs.is_empty() {
            html.push_str(
                "<tr><td colspan=\"3\" style=\"color:var(--dim)\">No organizations yet</td></tr>",
            );
        } else {
            for o in &orgs {
                let _ = write!(
                    html,
                    "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
                    short_id(&o.id),
                    html_escape(&o.name),
                    format_bytes(o.quota.capacity_bytes),
                );
            }
        }
    } else {
        html.push_str(
            "<tr><td colspan=\"3\" style=\"color:var(--dim)\">Tenant store not wired (single-node deploy)</td></tr>",
        );
    }
    html.push_str("</tbody></table></div>");

    // I-A7: projects, workloads and namespaces are the tenant's. This
    // fragment is polled and names no approval, so it does not show them.
    html.push_str(
        "<div class=\"chart-box\"><h3>Projects, workloads, namespaces</h3><p style=\"color:var(--dim)\">\
These are the tenant's. List them with the tenant's approval: <code>kiseki-admin tenant list \
--type project --access-request ID</code>.</p></div>",
    );
    Html(html)
}

// ---------------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct AuditQueryParams {
    /// Tenant id (UUID). Empty / unset = system shard.
    tenant: Option<String>,
    /// Event type filter — see `kiseki_audit::AuditEventType` variants.
    event_type: Option<String>,
    /// Severity — currently unused on the AuditOps surface; reserved
    /// so the CLI can pre-filter without changes here.
    #[allow(dead_code)]
    severity: Option<String>,
    /// Maximum events to return. Default 200.
    limit: Option<usize>,
    /// Sequence to start from (inclusive). Default 1.
    from: Option<u64>,
    /// D5: when true, return only the local node's audit shard.
    /// Default (false) fans out to all peers and merges results
    /// keyed by (tenant_id, sequence).
    #[serde(default)]
    local_only: bool,
    /// Internal — set by the coordinator on per-peer fan-out so the
    /// peer skips its own fan-out (avoids infinite loops). Operators
    /// should never set this directly.
    #[serde(default)]
    no_fanout: bool,
}

#[allow(clippy::too_many_lines)] // D5 fan-out logic is naturally long
/// Fan out the audit query to peers and merge what comes back.
///
/// Split out of [`api_audit_query`] so the handler stays readable: this is
/// the half that talks to other nodes, and it is where I-A2 / I-A3 gate
/// peer-supplied events via [`peer_event_in_scope`].
///
/// Returns `(merged_events, reachable_node_ids, unreachable_node_ids)`.
/// `merged` starts from `aggregated_local` and is deduped but not yet
/// sorted or truncated -- the caller does that.
async fn fan_out_audit(
    state: &UiState,
    params: &AuditQueryParams,
    tenant_id: Option<kiseki_common::ids::OrgId>,
    limit: usize,
    aggregated_local: Vec<serde_json::Value>,
) -> (Vec<serde_json::Value>, Vec<u64>, Vec<u64>) {
    // Build the peer fan-out target list. Skip self (matched by
    // node_id) and any peer with no resolvable metrics address.
    let metrics_port = state
        .node_info
        .metrics_addr
        .split(':')
        .next_back()
        .unwrap_or("9090")
        .to_owned();
    let self_node_id = state.node_info.node_id;
    let peers: Vec<(u64, String)> = state
        .node_info
        .raft_peers
        .iter()
        .filter(|(id, _)| *id != self_node_id)
        .map(|(id, addr)| {
            let host = addr.split(':').next().unwrap_or("127.0.0.1");
            (*id, format!("{host}:{metrics_port}"))
        })
        .collect();

    // Compose the per-peer query string. Cap fan-out by `since`
    // window + `limit` to bound the byte budget; per-peer responses
    // can be large, so we deliberately re-use the same limit budget
    // per peer (the coordinator then truncates the merged set).
    let mut qs = Vec::new();
    if let Some(t) = &params.tenant {
        qs.push(format!("tenant={}", urlencode(t)));
    }
    if let Some(t) = &params.event_type {
        qs.push(format!("event_type={}", urlencode(t)));
    }
    qs.push(format!("limit={limit}"));
    qs.push(format!("from={}", params.from.unwrap_or(1)));
    // Important: tell the peer NOT to fan out further.
    qs.push("no_fanout=true".into());
    let qs_joined = qs.join("&");

    // Present this node's own admin token to peers. `None` when the
    // operator runs with admin auth disabled, where no header is needed.
    let bearer: Option<&str> = state.auth.admin_token.as_deref().map(String::as_str);
    let mut merged: Vec<serde_json::Value> = aggregated_local;
    let mut unreachable: Vec<u64> = Vec::new();
    let mut reachable: Vec<u64> = vec![self_node_id];

    for (peer_id, host_port) in &peers {
        match fetch_peer_audit(host_port, &qs_joined, bearer).await {
            Ok(peer_events) => {
                reachable.push(*peer_id);
                for mut ev in peer_events {
                    // I-A2 / I-A3: a peer must not widen the caller's scope.
                    // Checked before the event enters `merged`, so an
                    // out-of-scope record never reaches the response.
                    if !peer_event_in_scope(&ev, tenant_id) {
                        tracing::warn!(
                            peer_id = *peer_id,
                            requested_tenant = ?params.tenant,
                            event_tenant = ?ev.get("tenant_id"),
                            "I-A2/I-A3: dropped out-of-scope audit event from peer"
                        );
                        continue;
                    }
                    // Tag with the originating node_id; the dedup key
                    // is (node_id, tenant_id, sequence) — without a
                    // node tag, two nodes may have overlapping local
                    // sequence numbers for the system shard.
                    if let Some(obj) = ev.as_object_mut() {
                        obj.entry("node_id").or_insert(serde_json::json!(peer_id));
                    }
                    merged.push(ev);
                }
            }
            Err(_) => unreachable.push(*peer_id),
        }
    }

    // Dedup by (node_id, tenant_id, sequence). Audit records carry
    // monotonic sequence per shard, so a single (node, tenant,
    // sequence) triple is the canonical id.
    let mut seen: std::collections::HashSet<(u64, String, u64)> = std::collections::HashSet::new();
    merged.retain(|ev| {
        let nid = ev
            .get("node_id")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let tid = ev
            .get("tenant_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let seq = ev
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        seen.insert((nid, tid, seq))
    });

    (merged, reachable, unreachable)
}

/// Record a cluster-admin cross-tenant audit read in the read tenant's own
/// shard, so the tenant's log shows who looked at it.
///
/// Appended only on reads the operator has opted into via
/// `KISEKI_AUDIT_CROSS_TENANT_READ`. Writing it to the *tenant's* shard
/// rather than the system shard is deliberate: the party with an interest
/// in knowing their audit trail was read is the tenant.
///
/// Committed before the read (route (a), D29d(d), 2026-12-19): `Err`
/// means the read must be refused, or the tenant's trail would miss it.
async fn record_cross_tenant_audit_read(
    state: &UiState,
    tenant: kiseki_common::ids::OrgId,
    endpoint: &'static str,
) -> Result<(), String> {
    super::tenant_reads::append_read_record(
        state,
        tenant,
        audit_text![
            "cluster-admin read this tenant's audit events via ",
            endpoint,
            " (permitted by KISEKI_AUDIT_CROSS_TENANT_READ)"
        ],
    )
    .await
}

/// The refusal body for a tenant-scoped audit query the operator has not
/// opted into. Names the knob so the refusal is actionable.
fn cross_tenant_audit_refusal() -> serde_json::Value {
    serde_json::json!({
        "error": "cluster-admin may not read tenant-scoped audit events",
        "detail": "the admin surface authenticates a token, not a tenant, so a \
    ?tenant= audit query through it is an unattributable cross-tenant read (I-A3). \
    Set KISEKI_AUDIT_CROSS_TENANT_READ=true to opt in; it is a documented security \
    downgrade and every read it permits is recorded in that tenant's audit shard.",
        "knob": "KISEKI_AUDIT_CROSS_TENANT_READ",
        "events": [],
    })
}

async fn api_audit_query(
    State(state): State<UiState>,
    Query(params): Query<AuditQueryParams>,
) -> axum::response::Response {
    let Some(audit) = state.audit.as_ref() else {
        return axum::Json(serde_json::json!({"events": [], "available": false})).into_response();
    };
    let tenant_id = parse_tenant(&params.tenant);
    // I-A3: refuse a tenant-scoped query from the cluster-admin surface
    // unless the operator opted in. Checked before the store is touched,
    // so a refusal cannot leak a count, a tip, or a timing signal.
    if let Some(tenant) = tenant_id {
        if !state.auth.cross_tenant_read_permitted() {
            return (
                axum::http::StatusCode::FORBIDDEN,
                axum::Json(cross_tenant_audit_refusal()),
            )
                .into_response();
        }
        // Also when `no_fanout` says a coordinator recorded the read: any
        // holder of the token can set it. A replicated log is never fanned
        // out, so a cluster still records one read once.
        if let Err(e) = record_cross_tenant_audit_read(&state, tenant, "/admin/audit/query").await {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "error": format!("audit log: {e}; the read could not be recorded"),
                    "events": [],
                })),
            )
                .into_response();
        }
    }
    let event_type = parse_event_type(params.event_type.as_deref());
    let limit = params.limit.unwrap_or(200);
    let query = AuditQuery {
        tenant_id,
        from: kiseki_common::ids::SequenceNumber(params.from.unwrap_or(1)),
        limit,
        event_type,
    };

    // Local query first — always.
    let (local_events, removed_before_ms) = audit.query_told(&query);
    let total = audit.total_events();

    // D5: fan out to peers when not explicitly local-only and not in
    // a per-peer recursion. Each peer record is keyed by `(node_id,
    // tenant_id, sequence)` for dedup; the global view sorts by
    // sequence and truncates to `limit`.
    // D29a 2d-3c (2d-1 review F2): every node serves the replicated log,
    // so a fan-out would show each record once per node. This replica is
    // the cluster view; it may trail the leader.
    let do_fanout = !params.local_only && !params.no_fanout && !audit.is_replicated();
    let aggregated_local = local_events
        .iter()
        .map(|e| audit_event_to_json(e, state.node_info.node_id))
        .collect::<Vec<_>>();

    if !do_fanout {
        return axum::Json(serde_json::json!({
            "events": aggregated_local,
            "total_events": total,
            "available": true,
            "aggregated": false,
            "node_id": state.node_info.node_id,
            // I-A8: 0 if none has left.
            "removed_before_ms": removed_before_ms,
        }))
        .into_response();
    }

    let (mut merged, reachable, unreachable) =
        fan_out_audit(&state, &params, tenant_id, limit, aggregated_local).await;

    // Sort newest-first by sequence; tie-break by node_id for
    // determinism. Then truncate to `limit` after the merge.
    merged.sort_by(|a, b| {
        let aseq = a
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let bseq = b
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        bseq.cmp(&aseq).then_with(|| {
            let an = a
                .get("node_id")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let bn = b
                .get("node_id")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            an.cmp(&bn)
        })
    });
    merged.truncate(limit);

    axum::Json(serde_json::json!({
        "events": merged,
        "total_events": total,
        "available": true,
        "aggregated": true,
        "node_id": state.node_info.node_id,
        "reachable_nodes": reachable,
        "unreachable_nodes": unreachable,
    }))
    .into_response()
}

/// Zero-trust tenant-scope check on an audit event returned by a *peer*
/// (`I-A2` / `I-A3`).
///
/// [`api_audit_query`] fans out to every peer's `/admin/audit/query` and
/// merges the
/// JSON it gets back. Those bytes are not this node's sharded store: a peer
/// that is compromised, buggy, or mid-reconfiguration can return events
/// scoped to a tenant the caller never asked for, and the merge previously
/// accepted them unconditionally, tagging a `node_id` and nothing more.
///
/// Within a single node this check would be tautological --
/// `AuditLog::append` derives the shard key from `event.tenant_id`, so every
/// event in shard `Tenant(x)` carries tenant `x` by construction, and all
/// three `AuditOps` implementations shard identically. Across the fan-out
/// boundary it is not tautological, which makes this the one place the two
/// verified predicates decide something rather than restating a property the
/// data structure already guarantees.
///
/// In correct operation this rejects nothing: a peer answering
/// `?tenant=X` returns shard `Tenant(X)`, and a peer answering the
/// cluster-admin view returns its system shard. It bites only on
/// misbehaviour, which is what makes it an enforcement point rather than a
/// filter.
fn peer_event_in_scope(
    ev: &serde_json::Value,
    req_tenant: Option<kiseki_common::ids::OrgId>,
) -> bool {
    let event_tenant = ev
        .get("tenant_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| uuid::Uuid::parse_str(s).ok());
    // I-A2 / I-A3: the same kernel-decided scope every local query applies.
    kiseki_audit::in_query_scope(event_tenant.map(kiseki_common::ids::OrgId), req_tenant)
}

fn audit_event_to_json(e: &kiseki_audit::AuditEvent, node_id: u64) -> serde_json::Value {
    serde_json::json!({
        "sequence": e.sequence.0,
        "type": format!("{:?}", e.event_type),
        "tenant_id": e.tenant_id.map(|t| t.0.to_string()),
        "actor": e.actor,
        "description": e.description,
        "wall_ms": e.timestamp.wall.millis_since_epoch,
        "node_id": node_id,
        // D32c, D39e: the FQDN of the node whose forward committed the
        // record; null for a record this node's group committed locally.
        // Cluster-admin surface only; a tenant export omits it (D39d).
        "origin_node": e.origin_node,
    })
}

/// Best-effort %-encode for URL query values. Matches the kiseki-admin
/// CLI's own `url_encode` semantics.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Fetch a peer's `/admin/audit/query` response and return its events
/// array. Adds a short timeout so a slow peer doesn't pin the
/// coordinator's connection pool. Implemented over `tokio::net` with
/// no extra HTTP client dependency.
/// Status code from a raw HTTP/1.1 response's status line.
///
/// Split out from [`fetch_peer_audit`] so the decision is testable without
/// a socket: the peer fan-out is the one path in this file that parses HTTP
/// by hand rather than going through axum's hyper layer.
fn http_status_of(response: &str) -> Option<u16> {
    let line = response.lines().next()?;
    if !line.starts_with("HTTP/") {
        return None;
    }
    line.split_whitespace().nth(1)?.parse::<u16>().ok()
}

async fn fetch_peer_audit(
    host_port: &str,
    query: &str,
    bearer: Option<&str>,
) -> Result<Vec<serde_json::Value>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::time::{timeout, Duration};

    let path = format!("/admin/audit/query?{query}");
    // The peer's `/admin/audit/query` is behind `admin_required`. Without
    // this header every fan-out got 401 in any deployment that sets
    // KISEKI_ADMIN_TOKEN, so the cluster-wide audit view returned only
    // local events. Dev/compose set KISEKI_ADMIN_AUTH_DISABLED=true, which
    // is why the gap never showed up there.
    let auth_header = bearer.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_port}\r\n{auth_header}Connection: close\r\n\r\n"
    );
    let connect_fut = TcpStream::connect(host_port);
    let mut stream = timeout(Duration::from_secs(2), connect_fut)
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| format!("connect: {e}"))?;
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write: {e}"))?;
    let mut buf = Vec::with_capacity(64 * 1024);
    let read_fut = stream.read_to_end(&mut buf);
    timeout(Duration::from_secs(5), read_fut)
        .await
        .map_err(|_| "read timeout".to_string())?
        .map_err(|e| format!("read: {e}"))?;
    let text = String::from_utf8_lossy(&buf);
    // Check the status before trusting the body. A non-2xx response is not
    // an event list: `admin_required` answers 401 with `{"error": ...}`,
    // which parses as JSON, has no `events` key, and so previously fell
    // through to `unwrap_or_default()` and returned `Ok(vec![])`. The peer
    // was then counted as *reachable* and the response still claimed
    // `"aggregated": true` while containing only this node's events --
    // a silently partial answer from an audit log, which is the one place
    // a confident-looking gap is least acceptable.
    let status = http_status_of(&text).ok_or("malformed HTTP status line")?;
    if status != 200 {
        return Err(format!("http {status}"));
    }
    let body_start = text
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .ok_or("malformed HTTP response")?;
    let header_lc = text[..body_start].to_ascii_lowercase();
    let raw_body = &text[body_start..];
    let body = if header_lc.contains("transfer-encoding: chunked") {
        decode_chunked_local(raw_body)
    } else {
        raw_body.to_string()
    };
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("decode: {e}"))?;
    Ok(resp
        .get("events")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

/// Minimal chunked-encoding decoder. Used only by the peer
/// audit-query fan-out path; the rest of the server uses axum's
/// hyper layer for chunked handling.
fn decode_chunked_local(input: &str) -> String {
    let mut result = String::new();
    let mut remaining = input;
    loop {
        let trimmed = remaining.trim_start();
        if trimmed.is_empty() {
            break;
        }
        let line_end = trimmed.find("\r\n").unwrap_or(trimmed.len());
        let size = usize::from_str_radix(trimmed[..line_end].trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let data_start = line_end + 2;
        if data_start + size <= trimmed.len() {
            result.push_str(&trimmed[data_start..data_start + size]);
            remaining = &trimmed[data_start + size..];
            if remaining.starts_with("\r\n") {
                remaining = &remaining[2..];
            }
        } else {
            result.push_str(&trimmed[data_start..]);
            break;
        }
    }
    result
}

/// What a reader must not take for nothing having happened (`I-A8`).
fn removed_before(before_ms: u64, now_ms: u64) -> Option<String> {
    let days = now_ms.saturating_sub(before_ms) / kiseki_audit::operations::limits::DAY_MS;
    let text = format!("What was recorded more than {days} days ago may have been removed.");
    (before_ms > 0).then_some(text)
}

async fn fragment_audit_table(
    State(state): State<UiState>,
    Query(params): Query<AuditQueryParams>,
) -> Html<String> {
    use std::fmt::Write;
    let Some(audit) = state.audit.as_ref() else {
        return Html(String::from(
            "<div class=\"alert-row\"><span class=\"dot blue\"></span><span class=\"msg\" style=\"color:var(--dim)\">Audit store not wired</span></div>",
        ));
    };
    let tenant_id = parse_tenant(&params.tenant);
    // I-A3, as in `api_audit_query`: the dashboard runs on the same
    // tenant-less admin principal, so the same refusal applies. Without it
    // this fragment is a second door to the data the JSON endpoint guards.
    if tenant_id.is_some() && !state.auth.cross_tenant_read_permitted() {
        return Html(String::from(
            "<div class=\"alert-row\"><span class=\"dot red\"></span><span class=\"msg\">\
Tenant-scoped audit events are not shown to cluster admins (I-A3). Set \
KISEKI_AUDIT_CROSS_TENANT_READ=true to opt in.</span></div>",
        ));
    }
    if let Some(tenant) = tenant_id {
        if record_cross_tenant_audit_read(&state, tenant, "/ui/fragment/audit-table")
            .await
            .is_err()
        {
            return Html(String::from(
                "<div class=\"alert-row\"><span class=\"dot red\"></span><span class=\"msg\">\
The audit log could not record this read, so it is not shown.</span></div>",
            ));
        }
    }
    let event_type = parse_event_type(params.event_type.as_deref());
    let query = AuditQuery {
        tenant_id,
        from: kiseki_common::ids::SequenceNumber(params.from.unwrap_or(1)),
        limit: params.limit.unwrap_or(50),
        event_type,
    };
    let (events, removed_before_ms) = audit.query_told(&query);
    let now_ms = crate::operation_records::running::now_ms();

    let mut html = removed_before(removed_before_ms, now_ms).map_or_else(String::new, |before| {
        format!("<div class=\"alert-row\"><span class=\"msg\">{before}</span></div>")
    });
    html.push_str(
        "<table><thead><tr><th>Seq</th><th>Type</th><th>Tenant</th><th>Actor</th><th>Description</th></tr></thead><tbody>",
    );
    if events.is_empty() {
        html.push_str(
            "<tr><td colspan=\"5\" style=\"color:var(--dim)\">No audit events recorded</td></tr>",
        );
    } else {
        for e in events.iter().rev() {
            let _ = write!(
                html,
                "<tr><td>{}</td><td>{:?}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                e.sequence.0,
                e.event_type,
                e.tenant_id
                    .map(|t| short_id(&t.0.to_string()))
                    .unwrap_or_else(|| "system".into()),
                html_escape(&e.actor),
                html_escape(&e.description),
            );
        }
    }
    html.push_str("</tbody></table>");
    Html(html)
}

// ---------------------------------------------------------------------------
// Config show
// ---------------------------------------------------------------------------

async fn api_admin_config(State(state): State<UiState>) -> impl IntoResponse {
    let knobs = [
        "KISEKI_NATIVE_TRANSPORT",
        "KISEKI_RAFT_FLUSH_INTERVAL_MS",
        "KISEKI_COMPOSITION_FLUSH_INTERVAL_MS",
        "KISEKI_CHUNK_FLUSH_INTERVAL_MS",
        "KISEKI_COMMITTER_PIPELINE_DEPTH",
        "KISEKI_PEER_DATA_ADDRS",
        "KISEKI_NATIVE_GATEWAY_POOL",
        "KISEKI_BACKUP_BACKEND",
        "KISEKI_ENABLE_TEST_KNOBS",
        "KISEKI_AUDIT_CROSS_TENANT_READ",
        "KISEKI_BDD_FAST",
        "KISEKI_DATA_ADDR",
        "KISEKI_ENDPOINT",
    ];
    let mut config = serde_json::Map::new();
    for k in knobs {
        let v = std::env::var(k).unwrap_or_default();
        config.insert(
            k.to_string(),
            serde_json::Value::String(if v.is_empty() {
                "(unset)".to_string()
            } else {
                v
            }),
        );
    }
    axum::Json(serde_json::json!({
        "node_id": state.node_info.node_id,
        "config": config,
    }))
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// The system key epochs this node holds: it seals under the current one
/// and opens with all of them. After a rotation each node follows within
/// `KISEKI_MASTER_KEY_POLL_SECS`, so this is where to see that it has.
/// Until 2026-12-26 this showed a store of the node's own that seals no
/// data (#367).
async fn api_keys_status(State(state): State<UiState>) -> impl IntoResponse {
    let Some(ring) = state.master_keys.load_full() else {
        return axum::Json(serde_json::json!({"available": false}));
    };
    let current = ring.current_epoch();
    let epochs: Vec<_> = ring
        .epochs()
        .iter()
        .map(|e| serde_json::json!({"epoch": e.0, "is_current": *e == current}))
        .collect();
    axum::Json(serde_json::json!({
        "available": true,
        "current_epoch": current.0,
        "epochs": epochs,
    }))
}

/// `POST /admin/keys/shred` destroys nothing and records nothing (D26a-iii).
/// Before 2026-12-19 it appended a crypto-shred force-override event to the
/// tenant's audit shard while no key was destroyed, so the audit log
/// recorded a shred that never happened. A tenant's keys are destroyed by
/// the keyserver: the tenant's own `ShredTenantKeys`, or the break-glass
/// `ProposeTenantShred` / `ApproveTenantShred` / `ExecuteTenantShred`
/// flow on `TenantKeyStoreService` (D26a).
async fn api_keys_shred() -> impl IntoResponse {
    (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        axum::Json(serde_json::json!({
            "error": "this endpoint does not destroy keys and records no shred",
            "detail": "crypto-shred runs on the keyserver: the tenant's own \
                       ShredTenantKeys, or the break-glass Propose/Approve/\
                       ExecuteTenantShred RPCs on TenantKeyStoreService",
        })),
    )
}

/// `POST /admin/keys/rotate` rotates nothing and records nothing. Before
/// 2026-12-22 it cut an epoch in this node's own key store, which seals no
/// data (#367), and answered "rotated" with no audit record (I-A7). The
/// key data is sealed under is rotated by the keyserver, which records it.
async fn api_keys_rotate() -> impl IntoResponse {
    (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        axum::Json(serde_json::json!({
            "error": "this endpoint does not rotate the key data is sealed under",
            "detail": "the keyserver rotates the system key, for a cluster admin: \
                       kiseki-admin keys rotate --reason TEXT",
        })),
    )
}

#[cfg(test)]
mod key_rotation_tests {
    use super::*;

    /// I-A7: a rotation that could not be recorded is not performed, and an
    /// operator is not told that one happened.
    #[tokio::test]
    async fn the_admin_api_does_not_claim_a_key_rotation() {
        let resp = api_keys_rotate().await.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
    }
}

// ---------------------------------------------------------------------------
// whoami (D6)
// ---------------------------------------------------------------------------

/// D6: surface the authenticated principal back to the client.
///
/// The metrics HTTP listener is plain HTTP today (operator-only,
/// firewalled to the admin VLAN). Reverse proxies (envoy, nginx)
/// typically forward the client cert's SAN in a header before
/// proxying to a backend; we honour the canonical ones so a TLS-
/// terminating proxy in front of this server still gives the client
/// a meaningful principal.
///
/// Headers consulted, in order:
/// - `x-kiseki-client-san` (kiseki convention)
/// - `x-ssl-client-san` (envoy default)
/// - `x-forwarded-client-cert` (proxy spec)
///
/// When no header is present, the response sets `san=null` and the
/// CLI prints "(no SAN) — connection is not mTLS-authenticated".
async fn api_whoami(
    State(state): State<UiState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let header_value = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let san = header_value("x-kiseki-client-san")
        .or_else(|| header_value("x-ssl-client-san"))
        .or_else(|| header_value("x-forwarded-client-cert"))
        .filter(|s| !s.is_empty());
    let tenant_id = header_value("x-kiseki-tenant-id");
    let workload_id = header_value("x-kiseki-workload-id");
    axum::Json(serde_json::json!({
        "node_id": state.node_info.node_id,
        "metrics_addr": state.node_info.metrics_addr,
        "san": san,
        "tenant_id": tenant_id,
        "workload_id": workload_id,
    }))
}

// ---------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------

async fn api_list_snapshots(State(_state): State<UiState>) -> impl IntoResponse {
    let mgr = crate::backup::runtime_backup_manager();
    let Some(mgr) = mgr else {
        return axum::Json(serde_json::json!({"available": false, "snapshots": []}));
    };
    let snaps = mgr.list_snapshots().await;
    let json: Vec<_> = snaps
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "snapshot_id": s.snapshot_id,
                "metadata_bytes": s.metadata_bytes,
                "data_bytes": s.data_bytes,
                "shard_count": s.shard_count,
                "created_at": s.created_at,
            })
        })
        .collect();
    axum::Json(serde_json::json!({"available": true, "snapshots": json}))
}

#[derive(serde::Deserialize, Default)]
struct CreateSnapshotBody {
    #[allow(dead_code)]
    note: Option<String>,
}

async fn api_create_snapshot(
    State(_state): State<UiState>,
    axum::Json(_body): axum::Json<CreateSnapshotBody>,
) -> impl IntoResponse {
    let mgr = crate::backup::runtime_backup_manager();
    let Some(mgr) = mgr else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "backups not configured"})),
        );
    };
    // No shard provider wired through UiState — snapshots created via
    // the HTTP path capture an empty shard set today. The full gRPC
    // path (`admin_grpc::AdminGrpc`) is still used for production
    // backups; this endpoint exists for the operator CLI ergonomics.
    match mgr.create_snapshot(&[]).await {
        Ok(snap) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({
                "status": "ok",
                "snapshot_id": snap.snapshot_id,
                "metadata_bytes": snap.metadata_bytes,
                "data_bytes": snap.data_bytes,
                "shard_count": snap.shard_count,
            })),
        ),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"error": e.to_string()})),
        ),
    }
}

#[derive(serde::Deserialize)]
struct RestoreSnapshotBody {
    snapshot_id: String,
}

async fn api_restore_snapshot(
    State(_state): State<UiState>,
    axum::Json(body): axum::Json<RestoreSnapshotBody>,
) -> impl IntoResponse {
    let mgr = crate::backup::runtime_backup_manager();
    let Some(mgr) = mgr else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "backups not configured"})),
        );
    };
    if body.snapshot_id.is_empty() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"error": "snapshot_id is required"})),
        );
    }
    match mgr.restore_snapshot(&body.snapshot_id).await {
        Ok(shards) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({
                "status": "ok",
                "shards_restored": shards.len(),
            })),
        ),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"error": e.to_string()})),
        ),
    }
}

// ---------------------------------------------------------------------------
// Drains
// ---------------------------------------------------------------------------

async fn api_list_drains(State(state): State<UiState>) -> impl IntoResponse {
    // #342: the draining set is the control plane's (ADR-035 §2).
    let Some(ctl) = state.cluster_control.as_ref() else {
        return axum::Json(serde_json::json!({"available": false, "drains": []}));
    };
    let draining = ctl.draining_nodes().await;
    let evicted = ctl.evicted_nodes().await;
    // Only that there is one: who asked, and why, is for the admins (ADR-047 R3-13).
    let forced = ctl.forced_removals().await;
    let drains: Vec<_> = draining
        .iter()
        .map(|n| {
            let state = if evicted.contains(n) {
                "Evicted"
            } else {
                "Draining"
            };
            let mut drain = serde_json::json!({"node_id": n.0, "state": state});
            if let Some(forced) = forced.iter().find(|r| r.request.node == *n) {
                drain["forced_removal"] = forced.number.into();
                drain["forced_removal_approved"] = forced.approved.is_some().into();
            }
            drain
        })
        .collect();
    axum::Json(serde_json::json!({"available": true, "drains": drains}))
}

#[derive(serde::Deserialize)]
struct DrainBody {
    node_id: u64,
    admin: Option<String>,
}

/// `POST /admin/drains` (ADR-035 §3, #342).
///
/// I-N4 first: refused unless the nodes that are neither the target nor
/// already draining can hold RF voters and every chunk's placement width
/// (`can_drain_node`, D28k). Then the drain is
/// replicated through the control plane (`SetNodeDraining`), and each shard
/// leader moves the node's voter slot to a caught-up learner before removing
/// it (`drain_driver`, I-N2/I-N3).
async fn api_drain(
    State(state): State<UiState>,
    axum::Json(body): axum::Json<DrainBody>,
) -> impl IntoResponse {
    use axum::http::StatusCode;
    let (Some(ctl), Some(store)) = (
        state.cluster_control.as_ref(),
        state.cluster_control_store.as_ref(),
    ) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(
                serde_json::json!({"error": "cluster control not wired (single-node deploy?)"}),
            ),
        );
    };
    let target = body.node_id;
    let nodes: Vec<u64> = state
        .node_info
        .raft_peers
        .iter()
        .map(|(id, _)| *id)
        .collect();
    if !nodes.contains(&target) {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": format!("unknown node {target}")})),
        );
    }
    if let Some(refused) = drain_capacity_refusal(
        &state,
        &nodes,
        &ctl.draining_nodes().await,
        target,
        body.admin.as_deref(),
    ) {
        return refused;
    }
    let admin = body.admin.unwrap_or_else(|| "admin-cli".to_string());
    let cmd = crate::cluster_control::ControlCommand::SetNodeDraining {
        node_id: kiseki_common::ids::NodeId(target),
        draining: true,
    };
    let (actor, claimed) = http_admin_actor(&state.auth, Some(admin.as_str()));
    let line = audit_text!["node ", target, ": Active -> Draining"];
    if let Err(e) = record_before(&state, actor, audit_text![line, ": requested", claimed]).await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(
                serde_json::json!({"error": format!("audit log: {e}; drain not attempted")}),
            ),
        );
    }
    match store.submit(cmd).await {
        Ok(_) => {
            tracing::info!(
                node = target,
                admin,
                "drain accepted (I-N3 replacement runs on each shard leader)"
            );
            record_outcome(&state, actor, audit_text![line, ": applied", claimed]).await;
            (
                StatusCode::ACCEPTED,
                axum::Json(serde_json::json!({
                    "status": "accepted",
                    "message": format!(
                        "node {target} draining: each shard leader promotes a caught-up \
                         learner, then removes node {target}"
                    ),
                })),
            )
        }
        Err(e) => {
            record_outcome(
                &state,
                actor,
                audit_text![line, ": refused: ", Reported(&e), claimed],
            )
            .await;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error": e.to_string()})),
            )
        }
    }
}

/// I-N4: the refusal for a drain the remaining nodes cannot absorb, with
/// its audit record, or `None` when the drain may proceed. Covers chunk
/// placements as well as voters (D28k): every chunk slot on the target
/// must move to a node that is not draining, so the rest must hold
/// `copies` nodes (6 under EC 4+2).
fn drain_capacity_refusal(
    state: &UiState,
    nodes: &[u64],
    draining: &std::collections::BTreeSet<kiseki_common::ids::NodeId>,
    target: u64,
    claimed_admin: Option<&str>,
) -> Option<(axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    let candidates = nodes
        .iter()
        .filter(|n| **n != target && !draining.contains(&kiseki_common::ids::NodeId(**n)))
        .count();
    let rf = crate::drain_driver::DRAIN_RF.max(usize::from(
        kiseki_chunk_cluster::defaults_for(nodes.len()).copies,
    ));
    if kiseki_control::node_drain_kernel::can_drain_node(
        u32::try_from(candidates).unwrap_or(u32::MAX),
        1,
        u32::try_from(rf).unwrap_or(u32::MAX),
    ) {
        return None;
    }
    if let Some(audit) = state.audit.as_ref() {
        let (actor, claimed) = http_admin_actor(&state.auth, claimed_admin);
        audit.append(crate::drain_driver::node_lifecycle_event(
            state.node_info.node_id,
            actor,
            audit_text![
                "node ",
                target,
                ": DrainRefused (I-N4: ",
                candidates,
                " other nodes not draining, RF=",
                rf,
                ")",
                claimed
            ],
        ));
    }
    Some((
        axum::http::StatusCode::CONFLICT,
        axum::Json(serde_json::json!({
            "error": format!(
                "DrainRefused: insufficient capacity to maintain RF={rf} \
                 ({candidates} other nodes are not draining); add a node first (I-N4)"
            ),
        })),
    ))
}

/// Route (a) for an immediate-class node lifecycle record (`theorem.md`
/// §4 (A); D29d(d), 2026-12-19): commit the request record before the
/// effect. `Err` means the effect must not be attempted.
async fn record_before(
    state: &UiState,
    actor: &'static str,
    description: AuditText,
) -> Result<(), kiseki_audit::error::AuditError> {
    let Some(audit) = state.audit.as_ref() else {
        return Ok(());
    };
    audit
        .append_committed(crate::drain_driver::node_lifecycle_event(
            state.node_info.node_id,
            actor,
            description,
        ))
        .await
}

/// The outcome record after the effect. Its failure is logged, not
/// returned: the effect has happened, and the trail shows the request.
async fn record_outcome(state: &UiState, actor: &'static str, description: AuditText) {
    if let Some(audit) = state.audit.as_ref() {
        if let Err(e) = audit
            .append_committed(crate::drain_driver::node_lifecycle_event(
                state.node_info.node_id,
                actor,
                description,
            ))
            .await
        {
            tracing::warn!(error = %e, "audit: lifecycle outcome record failed");
        }
    }
}

/// ADR-057 gate 1, finding 3: the HTTP admin surface authenticates one
/// shared bearer token, not a person, so an audit record's actor is the
/// token holder (or `unauthenticated` when admin auth is off). A name the
/// request body supplies is only a claim: it goes into the description,
/// marked unverified, never into `actor`.
pub(crate) fn http_admin_actor(
    auth: &super::auth::AuthConfig,
    claimed: Option<&str>,
) -> (&'static str, AuditText) {
    let actor = if auth.admin_auth_disabled || auth.admin_token.is_none() {
        "unauthenticated"
    } else {
        "http-admin-token"
    };
    // The claim is untrusted input copied into every lifecycle record, so
    // it is capped (adversary 2026-12-19: unbounded up to the JSON body
    // limit).
    let claimed = claimed.map_or_else(AuditText::default, |c| {
        let c: String = c.chars().take(MAX_CLAIMED_OPERATOR_CHARS).collect();
        audit_text![" (operator claimed: ", Typed(&c), ", unverified)"]
    });
    (actor, claimed)
}

/// The longest operator name a drain request may claim into the audit log.
const MAX_CLAIMED_OPERATOR_CHARS: usize = 64;

/// `POST /admin/drains/cancel` (I-N7): replacements already made stay.
async fn api_drain_cancel(
    State(state): State<UiState>,
    axum::Json(body): axum::Json<DrainBody>,
) -> impl IntoResponse {
    let Some(store) = state.cluster_control_store.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "cluster control not wired"})),
        );
    };
    // As `api_drain` does: an unknown node is refused before anything is
    // recorded or proposed (adversary 2026-12-19).
    if !state
        .node_info
        .raft_peers
        .iter()
        .any(|(id, _)| *id == body.node_id)
    {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": format!("unknown node {}", body.node_id)})),
        );
    }
    let cmd = crate::cluster_control::ControlCommand::SetNodeDraining {
        node_id: kiseki_common::ids::NodeId(body.node_id),
        draining: false,
    };
    let (actor, claimed) = http_admin_actor(&state.auth, body.admin.as_deref());
    let line = audit_text!["node ", body.node_id, ": drain cancelled (I-N7)"];
    if let Err(e) = record_before(&state, actor, audit_text![line, ": requested", claimed]).await {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(
                serde_json::json!({"error": format!("audit log: {e}; cancel not attempted")}),
            ),
        );
    }
    match store.submit(cmd).await {
        Ok(_) => {
            record_outcome(&state, actor, audit_text![line, ": applied", claimed]).await;
            (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({
                    "status": "ok",
                    "message": format!("drain cancelled for node {}", body.node_id),
                })),
            )
        }
        Err(e) => {
            record_outcome(
                &state,
                actor,
                audit_text![line, ": refused: ", Reported(&e), claimed],
            )
            .await;
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error": e.to_string()})),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Public type aliases for `UiState`
// ---------------------------------------------------------------------------

/// Trait object for the audit store. `Arc<dyn AuditOps>` lets the
/// runtime wire either the in-memory `AuditLog` or a Raft-backed
/// implementation behind the same handle.
pub type AuditHandle = Arc<dyn AuditOps + Send + Sync>;

/// Tenant store handle.
pub type TenantHandle = Arc<TenantStore>;

/// Namespace store handle.
pub type NamespaceHandle = Arc<kiseki_control::namespace::NamespaceStore>;

/// Drain orchestrator handle.
pub type DrainHandle = Arc<kiseki_control::node_lifecycle::DrainOrchestrator>;

// ---------------------------------------------------------------------------
// Prometheus text helpers
// ---------------------------------------------------------------------------

/// One sample row parsed from Prometheus text format.
#[derive(Debug, Clone)]
struct Sample {
    labels: std::collections::HashMap<String, String>,
    value: f64,
}

fn sample_to_json(s: &Sample) -> serde_json::Value {
    serde_json::json!({
        "labels": s.labels,
        "value": s.value,
    })
}

fn parse_counter_with_labels(text: &str, name: &str, _labels: &[&str]) -> Vec<Sample> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        // Match either `name ` (no labels) or `name{`.
        let matched = if line.starts_with(name) {
            let after = &line[name.len()..];
            after.starts_with('{') || after.starts_with(' ')
        } else {
            false
        };
        if !matched {
            continue;
        }
        if let Some(sample) = parse_sample_after_name(&line[name.len()..]) {
            out.push(sample);
        }
    }
    out
}

fn parse_gauge_with_labels(text: &str, name: &str, labels: &[&str]) -> Vec<Sample> {
    parse_counter_with_labels(text, name, labels)
}

fn parse_sample_after_name(rest: &str) -> Option<Sample> {
    let rest = rest.trim_start();
    let (labels_str, value_str) = if let Some(stripped) = rest.strip_prefix('{') {
        let end = stripped.find('}')?;
        let label_block = &stripped[..end];
        let value_part = stripped[end + 1..].trim();
        (Some(label_block), value_part)
    } else {
        (None, rest.trim_start())
    };
    let value = value_str
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())?;
    let mut labels = std::collections::HashMap::new();
    if let Some(block) = labels_str {
        for pair in block.split(',') {
            let pair = pair.trim();
            if let Some((k, v)) = pair.split_once('=') {
                let v = v.trim().trim_matches('"');
                labels.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    Some(Sample { labels, value })
}

// ---------------------------------------------------------------------------
// Formatters
// ---------------------------------------------------------------------------

fn short_id(s: &str) -> String {
    if s.len() <= 12 {
        s.to_string()
    } else {
        format!("{}…", &s[..12])
    }
}

fn short_hex(s: &str) -> String {
    if s.len() <= 8 {
        s.to_string()
    } else {
        s[..8].to_string()
    }
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_099_511_627_776 {
        format!("{:.1} TB", bytes as f64 / 1_099_511_627_776.0)
    } else if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn parse_tenant(s: &Option<String>) -> Option<kiseki_common::ids::OrgId> {
    s.as_deref()
        .filter(|s| !s.is_empty() && *s != "system")
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .map(kiseki_common::ids::OrgId)
}

fn parse_event_type(s: Option<&str>) -> Option<kiseki_audit::AuditEventType> {
    use kiseki_audit::AuditEventType as T;
    let s = s?.to_ascii_lowercase();
    let s = s.replace('-', "");
    Some(match s.as_str() {
        "keygeneration" => T::KeyGeneration,
        "keyrotation" => T::KeyRotation,
        "keydestruction" => T::KeyDestruction,
        "keyaccess" => T::KeyAccess,
        "reencryption" => T::ReEncryption,
        "dataread" => T::DataRead,
        "datawrite" => T::DataWrite,
        "datadelete" => T::DataDelete,
        "authsuccess" => T::AuthSuccess,
        "authfailure" => T::AuthFailure,
        "tenantlifecycle" => T::TenantLifecycle,
        "adminaction" => T::AdminAction,
        "policychange" => T::PolicyChange,
        "maintenancemode" => T::MaintenanceMode,
        "advisoryworkflow" => T::AdvisoryWorkflow,
        "advisoryhint" => T::AdvisoryHint,
        "advisorybudgetexceeded" => T::AdvisoryBudgetExceeded,
        "securitydowngradeenabled" => T::SecurityDowngradeEnabled,
        "nativelease" => T::NativeLease,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// D32c: the cluster-admin audit JSON names the node whose forward
    /// committed a record (its FQDN, D39e), and null for a local record.
    #[test]
    fn the_admin_audit_json_shows_the_origin_node() {
        let mut e = kiseki_audit::AuditEvent {
            sequence: kiseki_common::ids::SequenceNumber(1),
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(1),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            event_type: kiseki_audit::AuditEventType::AdminAction,
            tenant_id: None,
            actor: "a".into(),
            description: "d".into(),
            origin_node: Some("storage-2.example".into()),
        };
        let j = super::audit_event_to_json(&e, 1);
        assert_eq!(j["origin_node"], "storage-2.example");
        e.origin_node = None;
        let j = super::audit_event_to_json(&e, 1);
        assert!(j["origin_node"].is_null());
    }

    /// D38b S1 review F2: the local bridges dial the management listener
    /// when one is set, at its own interface unless it is unspecified.
    #[test]
    fn local_admin_endpoint_follows_the_management_listener() {
        assert_eq!(
            local_admin_endpoint_url(None, None),
            "http://127.0.0.1:9100"
        );
        assert_eq!(
            local_admin_endpoint_url(Some("0.0.0.0:9500"), None),
            "http://127.0.0.1:9500"
        );
        assert_eq!(
            local_admin_endpoint_url(Some("0.0.0.0:9500"), Some("0.0.0.0:9600")),
            "http://127.0.0.1:9600"
        );
        assert_eq!(
            local_admin_endpoint_url(Some("0.0.0.0:9500"), Some("10.1.0.7:9600")),
            "http://10.1.0.7:9600"
        );
        assert_eq!(
            local_admin_endpoint_url(Some("0.0.0.0:9500"), Some(" ")),
            "http://127.0.0.1:9500"
        );
    }

    use super::*;

    /// ADR-057 gate 1, finding 3: a name in the request body never becomes
    /// the audit actor.
    #[test]
    fn a_claimed_operator_name_is_not_the_audit_actor() {
        let mut auth = crate::web::auth::AuthConfig {
            admin_token: Some(std::sync::Arc::new("t".to_owned())),
            ..Default::default()
        };
        let (actor, claimed) = http_admin_actor(&auth, Some("mallory"));
        assert_eq!(actor, "http-admin-token");
        assert!(claimed.contains("\"mallory\"") && claimed.contains("unverified"));
        auth.admin_auth_disabled = true;
        assert_eq!(http_admin_actor(&auth, None).0, "unauthenticated");
        assert_eq!(http_admin_actor(&auth, None).1, "");
    }

    // --- I-A2 / I-A3: peer audit fan-out scope enforcement ---------------
    //
    // These assert on the decision a *peer-supplied* event gets, which is
    // the only place the two verified predicates are not restating the
    // store's sharding. Each case is one a lying or confused peer can
    // actually produce.

    fn org(n: u128) -> kiseki_common::ids::OrgId {
        kiseki_common::ids::OrgId(uuid::Uuid::from_u128(n))
    }

    /// Event as a peer's `/api/audit` serialises it (see `audit_event_to_json`).
    fn peer_event(tenant: Option<u128>) -> serde_json::Value {
        serde_json::json!({
            "sequence": 7,
            "type": "KeyGeneration",
            "tenant_id": tenant.map(|n| uuid::Uuid::from_u128(n).to_string()),
            "actor": "peer",
            "description": "d",
            "wall_ms": 1,
        })
    }

    // --- D5 peer fan-out: a non-200 is not an event list ----------------

    #[test]
    fn scenario_peer_audit_status_parses_ok_and_error_responses() {
        assert_eq!(
            http_status_of("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{}"),
            Some(200)
        );
        assert_eq!(
            http_status_of("HTTP/1.1 401 Unauthorized\r\n\r\n{\"error\":\"x\"}"),
            Some(401)
        );
        assert_eq!(
            http_status_of("HTTP/1.1 503 Service Unavailable\r\n\r\n"),
            Some(503)
        );
    }

    #[test]
    fn scenario_peer_audit_status_rejects_a_non_http_response() {
        // Must be None, not a default of 200: treating garbage as success is
        // how the 401 body became an empty-but-successful event list.
        assert_eq!(http_status_of("garbage"), None);
        assert_eq!(http_status_of(""), None);
        assert_eq!(http_status_of("HTTP/1.1 notanumber OK"), None);
    }

    #[test]
    fn scenario_peer_audit_401_body_has_no_events_key() {
        // Pins the premise of the bug: the 401 body `admin_required` sends is
        // valid JSON, so `.get("events")` yields None and the old code path
        // returned Ok(vec![]) -- a reachable peer contributing nothing.
        let body: serde_json::Value = serde_json::json!({"error": "missing Authorization"});
        assert!(body.get("events").is_none());
    }

    #[test]
    fn scenario_audit_fanout_tenant_scoped_accepts_the_requested_tenant() {
        assert!(peer_event_in_scope(&peer_event(Some(42)), Some(org(42))));
    }

    #[test]
    fn scenario_audit_fanout_tenant_scoped_rejects_a_foreign_tenant() {
        // The cross-tenant leak: a peer answering `?tenant=42` hands back an
        // event scoped to tenant 43.
        assert!(!peer_event_in_scope(&peer_event(Some(43)), Some(org(42))));
    }

    #[test]
    fn scenario_audit_fanout_tenant_scoped_rejects_a_system_event() {
        // I-A2 requires `has_event_tenant`; an untenanted event is not part
        // of any tenant's export.
        assert!(!peer_event_in_scope(&peer_event(None), Some(org(42))));
    }

    #[test]
    fn scenario_audit_fanout_cluster_admin_rejects_a_tenant_scoped_event() {
        // I-A3: the cluster-admin view is system-level only. This is the
        // case the merge previously accepted.
        assert!(!peer_event_in_scope(&peer_event(Some(42)), None));
    }

    #[test]
    fn scenario_audit_fanout_cluster_admin_accepts_a_system_event() {
        assert!(peer_event_in_scope(&peer_event(None), None));
    }

    #[test]
    fn scenario_audit_fanout_treats_an_unparseable_tenant_as_no_scope() {
        // A peer could return a tenant_id that is not a UUID. It must not
        // satisfy a tenant-scoped request, and it must not be smuggled into
        // the cluster-admin view either -- the string is evidence the event
        // *is* tenant-scoped, so failing open on a parse error would be the
        // leak in a different coat. We treat unparseable as "no scope",
        // which rejects it from the tenant export; the cluster-admin arm
        // accepts it, so assert the tenant-export arm explicitly.
        let ev = serde_json::json!({ "sequence": 1, "tenant_id": "not-a-uuid" });
        assert!(!peer_event_in_scope(&ev, Some(org(42))));
    }

    #[test]
    fn scenario_audit_fanout_rejects_a_tenant_whose_low_half_collides() {
        // `include_in_tenant_export` compares both 64-bit halves. A peer
        // returning a tenant that shares the low half but not the high half
        // must still be rejected -- the case a single-u64 comparison would
        // have let through.
        let req = kiseki_common::ids::OrgId(uuid::Uuid::from_u64_pair(1, 9));
        let ev = serde_json::json!({
            "tenant_id": uuid::Uuid::from_u64_pair(2, 9).to_string(),
        });
        assert!(!peer_event_in_scope(&ev, Some(req)));
    }

    #[test]
    fn parse_sample_no_labels() {
        let s = parse_sample_after_name(" 42").unwrap();
        assert!(s.labels.is_empty());
        assert!((s.value - 42.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_sample_with_labels() {
        let s = parse_sample_after_name(r#"{source_node="1",leader_node="2"} 7"#).unwrap();
        assert_eq!(s.labels.get("source_node").unwrap(), "1");
        assert_eq!(s.labels.get("leader_node").unwrap(), "2");
        assert!((s.value - 7.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_counter_filters_out_other_metrics() {
        let text = "# HELP foo\n\
                    # TYPE foo counter\n\
                    foo 1\n\
                    foo_bar{x=\"y\"} 99\n\
                    other 100\n";
        let rows = parse_counter_with_labels(text, "foo", &[]);
        // Prefix-check requires the next char to be `{` or ` ` so
        // `foo_bar` is filtered out.
        assert_eq!(rows.len(), 1);
        assert!((rows[0].value - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn event_type_parsing_accepts_dashes_and_case() {
        assert!(matches!(
            parse_event_type(Some("key-rotation")),
            Some(kiseki_audit::AuditEventType::KeyRotation)
        ));
        assert!(matches!(
            parse_event_type(Some("KEYROTATION")),
            Some(kiseki_audit::AuditEventType::KeyRotation)
        ));
        assert!(parse_event_type(Some("bogus")).is_none());
    }

    #[test]
    fn tenant_parsing_handles_system_and_empty() {
        assert!(parse_tenant(&None).is_none());
        assert!(parse_tenant(&Some(String::new())).is_none());
        assert!(parse_tenant(&Some("system".into())).is_none());
        let id = uuid::Uuid::new_v4();
        let parsed = parse_tenant(&Some(id.to_string())).unwrap();
        assert_eq!(parsed.0, id);
    }

    #[test]
    fn short_id_truncates_long_uuids() {
        let long = "12345678901234567890";
        // 12 ASCII chars + 3 bytes for the "…" ellipsis = 15
        let s = short_id(long);
        assert_eq!(s.chars().count(), 13);
        assert!(s.ends_with('…'));
    }

    // --- D2: per-device pool gauges show up in /admin/pools shape -----

    #[test]
    fn parse_device_gauge_with_pool_and_kind_labels() {
        let text = "# HELP kiseki_pool_device_capacity_bytes Per-device capacity\n\
                    # TYPE kiseki_pool_device_capacity_bytes gauge\n\
                    kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-1\",kind=\"total\"} 1000\n\
                    kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-1\",kind=\"used\"} 400\n\
                    kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-1\",kind=\"free\"} 600\n\
                    kiseki_pool_device_capacity_bytes{pool=\"warm\",device_id=\"d-2\",kind=\"total\"} 5000\n";
        let rows = parse_gauge_with_labels(
            text,
            "kiseki_pool_device_capacity_bytes",
            &["pool", "device_id", "kind"],
        );
        assert_eq!(rows.len(), 4, "expected 4 sample rows, got {}", rows.len());
        let hot_d1_total = rows
            .iter()
            .find(|s| {
                s.labels.get("pool").map(String::as_str) == Some("hot")
                    && s.labels.get("device_id").map(String::as_str) == Some("d-1")
                    && s.labels.get("kind").map(String::as_str) == Some("total")
            })
            .expect("hot/d-1/total row");
        assert!((hot_d1_total.value - 1000.0).abs() < f64::EPSILON);
    }

    #[test]
    fn build_per_device_pool_rows_groups_by_device() {
        let text = "kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-1\",kind=\"total\"} 1000\n\
                    kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-1\",kind=\"used\"} 400\n\
                    kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-1\",kind=\"free\"} 600\n\
                    kiseki_pool_device_capacity_bytes{pool=\"hot\",device_id=\"d-2\",kind=\"total\"} 2000\n";
        let rows = build_per_device_rows(text);
        assert_eq!(rows.len(), 2, "expected 2 device rows, got {}", rows.len());
        let d1 = rows.iter().find(|r| r.device_id == "d-1").expect("d-1 row");
        assert_eq!(d1.pool, "hot");
        assert_eq!(d1.total_bytes, 1000);
        assert_eq!(d1.used_bytes, 400);
        assert_eq!(d1.free_bytes, 600);
        let d2 = rows.iter().find(|r| r.device_id == "d-2").expect("d-2 row");
        assert_eq!(d2.total_bytes, 2000);
        // Missing `used`/`free` rows default to 0; free derives from
        // total - used when missing.
        assert_eq!(d2.used_bytes, 0);
        assert_eq!(d2.free_bytes, 2000);
    }

    // --- PR #232 review blocker: handler-vs-apply-hook race ------------

    /// Minimal `LogOps` stub: records `append_delta` calls (the path
    /// `emit_namespace_create` takes) and optionally fails them, so
    /// the tests can assert both the delta emit and the no-rollback
    /// failure semantics.
    #[derive(Default)]
    struct RecordingNamespaceLog {
        fail_appends: bool,
        appends: std::sync::Mutex<Vec<kiseki_log::traits::AppendDeltaRequest>>,
    }

    #[async_trait::async_trait]
    impl kiseki_log::LogOps for RecordingNamespaceLog {
        async fn append_once(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
            _seq: kiseki_log::intent::PerspectiveSeq,
        ) -> Result<kiseki_log::traits::Placed, kiseki_log::error::LogError> {
            let at = self.append_chunk_and_delta_with_forwarding(req).await?;
            Ok(kiseki_log::traits::Placed::In(at))
        }

        async fn put_intent_and_fan(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _intent: kiseki_log::intent::WriteIntent,
        ) -> Result<(), kiseki_log::error::LogError> {
            Err(kiseki_log::error::LogError::Unavailable)
        }

        async fn append_delta(
            &self,
            req: kiseki_log::traits::AppendDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            if self.fail_appends {
                return Err(kiseki_log::error::LogError::Unavailable);
            }
            self.appends.lock().unwrap().push(req);
            Ok(kiseki_common::ids::SequenceNumber(1))
        }

        async fn append_chunk_and_delta(
            &self,
            _req: kiseki_log::traits::AppendChunkAndDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            Err(kiseki_log::error::LogError::Unavailable)
        }

        async fn read_deltas(
            &self,
            _req: kiseki_log::traits::ReadDeltasRequest,
        ) -> Result<Vec<kiseki_log::delta::Delta>, kiseki_log::error::LogError> {
            Err(kiseki_log::error::LogError::Unavailable)
        }

        async fn shard_health(
            &self,
            shard_id: kiseki_common::ids::ShardId,
        ) -> Result<kiseki_log::shard::ShardInfo, kiseki_log::error::LogError> {
            Err(kiseki_log::error::LogError::ShardNotFound(shard_id))
        }

        async fn set_maintenance(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _enabled: bool,
        ) -> Result<(), kiseki_log::error::LogError> {
            Ok(())
        }

        async fn truncate_log(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            Ok(kiseki_common::ids::SequenceNumber(0))
        }

        async fn compact_shard(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
        ) -> Result<u64, kiseki_log::error::LogError> {
            Ok(0)
        }

        fn create_shard(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _tenant_id: kiseki_common::ids::OrgId,
            _node_id: kiseki_common::ids::NodeId,
            _config: kiseki_log::shard::ShardConfig,
        ) {
        }

        fn update_shard_range(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _range_start: [u8; 32],
            _range_end: [u8; 32],
        ) {
        }

        fn set_shard_state(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _state: kiseki_log::shard::ShardState,
        ) {
        }

        fn set_shard_config(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _config: kiseki_log::shard::ShardConfig,
        ) {
        }

        async fn register_consumer(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _consumer: &str,
            _position: kiseki_common::ids::SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            Ok(())
        }

        async fn advance_watermark(
            &self,
            _shard_id: kiseki_common::ids::ShardId,
            _consumer: &str,
            _position: kiseki_common::ids::SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            Ok(())
        }
    }

    fn race_fidelity() -> crate::cluster_control::NamespaceFidelity {
        crate::cluster_control::NamespaceFidelity {
            tier_policy: vec![kiseki_composition::namespace::TierQuota {
                tier: "fast".to_owned(),
                quota_bytes: 1024,
            }],
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools {
                inline: Some("fast".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// PR #232 review blocker (handler-vs-hook race): the control-
    /// plane submit's responder fires before `dispatch_hook`, so the
    /// apply hook's `GatewayNamespaceRegistrar` can register the
    /// namespace BEFORE the admin handler's #93 block resumes. The
    /// old `is_none()` guard then skipped both the full-fidelity
    /// `add_namespace` and the `NamespaceCreate` delta emit. The
    /// block is now unconditional: hook-first ordering must still end
    /// with the handler's policy in the store AND exactly one delta
    /// emitted.
    #[tokio::test]
    async fn handler_block_overwrites_hook_registration_and_emits_delta() {
        let comps = kiseki_composition::composition::CompositionStore::new();
        let log = RecordingNamespaceLog::default();

        let ns_id = kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(0x232));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1));

        // Hook wins the race. Modeled as a defaults-only record (the
        // pre-#232 worst case) to prove the handler's write wins even
        // against a divergent earlier registration.
        comps.add_namespace(kiseki_composition::namespace::Namespace {
            id: ns_id,
            tenant_id: tenant,
            shard_id: shard,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: Default::default(),
            read_staleness_pref_ms: None,
        });

        // The handler block then runs unconditionally with the
        // request-supplied fidelity.
        let fidelity = race_fidelity();
        let ns = fidelity.to_namespace(ns_id, tenant, shard);
        register_created_namespace_locally(&comps, &log, &ns).await;

        // Final state carries the handler's policy (not the hook's
        // defaults) ...
        let got = comps.namespace(ns_id).expect("namespace registered");
        assert_eq!(
            got.tier_policy, ns.tier_policy,
            "handler's tier policy wins"
        );
        assert_eq!(got.size_band_pools, ns.size_band_pools);

        // ... AND the NamespaceCreate delta was emitted, with the
        // full fidelity in its payload.
        let appends = log.appends.lock().unwrap();
        assert_eq!(appends.len(), 1, "exactly one NamespaceCreate delta");
        assert_eq!(
            appends[0].operation,
            kiseki_log::delta::OperationType::NamespaceCreate
        );
        let decoded =
            kiseki_composition::composition::decode_namespace_create_payload(&appends[0].payload)
                .expect("payload decodes");
        assert_eq!(decoded.tier_policy, ns.tier_policy);
        assert_eq!(decoded.size_band_pools, ns.size_band_pools);
    }

    /// PR #232: a failed delta emit must NOT roll back the local
    /// registration. The historical rollback predates the apply-hook
    /// registrar — with every node registering via its own apply hook
    /// (full fidelity), removing the local record here would clobber
    /// the hook's valid registration and leave the namespace
    /// unwritable on this node only.
    #[tokio::test]
    async fn handler_block_keeps_registration_when_delta_emit_fails() {
        let comps = kiseki_composition::composition::CompositionStore::new();
        let log = RecordingNamespaceLog {
            fail_appends: true,
            ..Default::default()
        };

        let ns_id = kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(0x233));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1));

        let ns = race_fidelity().to_namespace(ns_id, tenant, shard);
        register_created_namespace_locally(&comps, &log, &ns).await;

        let got = comps
            .namespace(ns_id)
            .expect("registration survives delta-emit failure");
        assert_eq!(got.tier_policy, ns.tier_policy);
    }

    // --- D29a-ii: node lifecycle records are owed before the effect ------

    use kiseki_audit::testing::RefusingAudit;

    /// The place of the audit log's segments cannot be made or changed by an operator, however
    /// its id is written.
    #[tokio::test]
    async fn the_audit_segments_are_no_operators_namespace() {
        use tower::ServiceExt as _;
        let state = drain_state(Arc::new(RefusingAudit)).await;
        let routes = admin_extra_routes().with_state(state);
        let post = |path: String, body: String| {
            let request = axum::http::Request::post(path)
                .body(axum::body::Body::from(body))
                .unwrap();
            let routes = routes.clone();
            async move { routes.oneshot(request).await.unwrap().status() }
        };
        let own = uuid::Uuid::max();
        let other = uuid::Uuid::from_u128(7).to_string();
        let spelled = [
            own.to_string(),
            own.simple().to_string(),
            own.to_string().to_uppercase(),
            own.to_string().replacen('f', "%66", 1),
        ];
        for what in ["size-band-pools", "tier-policy", "read-staleness"] {
            let at = |id: &str| format!("/admin/topology/namespaces/{id}/{what}");
            for id in &spelled {
                let status = post(at(id), "{}".to_owned()).await;
                assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{what} {id}");
            }
            let status = post(at(&other), "{}".to_owned()).await;
            assert_ne!(status, axum::http::StatusCode::FORBIDDEN, "{what}");
        }
        let body = |id: &str| {
            serde_json::json!({ "namespace_id": id, "tenant_id": own, "shards": 1 }).to_string()
        };
        for id in &spelled[..3] {
            let status = post("/admin/topology/namespaces".to_owned(), body(id)).await;
            assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{id}");
        }
    }

    /// A five-node view over a real single-node control-plane store.
    async fn drain_state(audit: AuditHandle) -> UiState {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let store = crate::cluster_control::OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::new(crate::cluster_control::NoopApplyHook),
            true,
            None,
            None,
            None,
        )
        .await
        .expect("control store");
        UiState {
            aggregator: Arc::new(crate::web::aggregator::MetricsAggregator::new(
                "127.0.0.1:9090".to_owned(),
                10,
            )),
            metrics_encode: Arc::new(String::new),
            diagnostics: crate::web::events::new_shared(),
            log_store: None,
            node_info: crate::web::api::NodeInfo {
                node_id: 1,
                s3_addr: String::new(),
                nfs_addr: String::new(),
                metrics_addr: String::new(),
                raft_peers: (1..=5).map(|n| (n, format!("127.0.0.1:{n}"))).collect(),
            },
            compositions: None,
            local_chunk_store: None,
            cluster_control: Some(Arc::new(store.state())),
            cluster_control_store: Some(Arc::new(store)),
            rights: None,
            audit: Some(audit),
            master_keys: kiseki_gateway::master_keys::MasterKeySlot::default(),
            tenants: None,
            namespaces: None,
            access_requests: None,
            drain: None,
            auth: crate::web::auth::AuthConfig::default(),
        }
    }

    fn first_record(
        audit: &kiseki_audit::store::AuditLog,
        tenant: kiseki_common::ids::OrgId,
    ) -> Option<String> {
        let trail = audit.query(&kiseki_audit::store::AuditQuery {
            tenant_id: Some(tenant),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 9,
            event_type: None,
        });
        trail.first().map(|e| e.description.clone().into_string())
    }

    /// A namespace created by name is the bucket of that name.
    async fn created_by_name(
        state: &UiState,
        audit: &kiseki_audit::store::AuditLog,
        tenant: kiseki_common::ids::OrgId,
    ) {
        let control = state.cluster_control_store.clone().unwrap();
        let named = format!(
            r#"{{"namespace_id":"patients","tenant_id":"{}","shards":1,"compliance_tags":["hipaa"]}}"#,
            tenant.0
        );
        let made = api_create_sharded_namespace(State(state.clone()), named)
            .await
            .0;
        assert_eq!(made, axum::http::StatusCode::CREATED);
        let bucket = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"patients");
        let first = first_record(audit, tenant);
        let want = format!(
            "CreateNamespace {bucket} (1 shards, via admin topology route, \
             compliance tags [Hipaa]): requested"
        );
        assert_eq!(first, Some(want));
        let kept = control.state().namespace(&bucket.to_string()).await;
        assert_eq!(
            kept.expect("kept as S3 asks for it")
                .fidelity
                .compliance_tags
                .len(),
            1
        );
    }

    /// @lemma I-Acc3. An operator's namespace has the list that the tenant's admin gave
    /// new ones, from the start, and is not made if nobody can read it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_operator_makes_a_namespace_as_the_tenant_wants_it() {
        use crate::cluster_control::{access_keys, current::Current, rights};
        use crate::cluster_control::{ControlCommand, ControlResponse};
        use axum::http::StatusCode;
        let made = access_keys::tests::access_keys_from(Arc::default()).await;
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let mut state = drain_state(audit as AuditHandle).await;
        state.cluster_control = Some(Arc::new(made.store.state()));
        state.cluster_control_store = Some(Arc::clone(&made.store));
        let copy = Current::watch(Arc::clone(&made.store));
        let keys =
            Arc::clone(&made.tenant_keys) as Arc<dyn kiseki_composition::naming::NameKeySource>;
        let kept = rights::KeptRights::new(copy, Arc::clone(&keys), None);
        state.rights = Some(Arc::new(kept));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));
        let create = |n: u128| {
            let id = uuid::Uuid::from_u128(n);
            let body = format!(r#"{{"namespace_id":"{id}","tenant_id":"{}"}}"#, tenant.0);
            let state = state.clone();
            async move {
                let answer = api_create_sharded_namespace(State(state.clone()), body).await;
                let control = state.cluster_control.expect("a control plane");
                let ns = kiseki_common::ids::NamespaceId(id);
                (answer.0, control.namespace_rights(ns).await)
            }
        };
        let set = |rights, replaces| {
            let cmd = ControlCommand::SetTenantRights {
                tenant_id: tenant,
                replaces,
                rights,
            };
            let store = Arc::clone(&made.store);
            async move {
                let answer = store.submit(cmd).await.expect("submitted");
                assert!(matches!(answer, ControlResponse::Applied), "{answer:?}");
            }
        };
        assert_eq!(
            create(0xa1).await,
            (StatusCode::CREATED, (Some(tenant), None))
        );

        let key = keys.name_key(tenant).await.expect("a key");
        let change = uuid::Uuid::from_u128(5);
        let shut = kiseki_common::rights::TenantRights::default();
        let shut = kiseki_composition::rights::SealedRecord::of_tenant(
            tenant,
            &shut,
            change,
            key.as_ref(),
        );
        set(shut.expect("sealed"), None).await;
        let (status, (owner, list)) = create(0xa2).await;
        assert_eq!((status, owner), (StatusCode::CREATED, Some(tenant)));
        assert!(list.is_some(), "without what the settings give");

        let elsewhere = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(2));
        // Another tenant's settings in the place of these.
        set(rights::tests::sealed_settings(elsewhere), Some(change)).await;
        assert_eq!(
            create(0xa3).await,
            (StatusCode::SERVICE_UNAVAILABLE, (None, None))
        );
    }

    /// I-K9, I-CS2: a namespace's tags and its preference reach the control
    /// plane, whence every gateway takes them; the preference is recorded
    /// first (I-A7). What nothing would follow is refused.
    #[tokio::test]
    async fn a_namespaces_tags_and_preference_are_kept_in_the_control_plane() {
        use axum::http::StatusCode;
        use kiseki_common::ids::{NamespaceId, OrgId};
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let mut state = drain_state(Arc::clone(&audit) as AuditHandle).await;
        let comps = Arc::new(kiseki_composition::composition::CompositionStore::new());
        state.compositions = Some(Arc::clone(&comps));
        let control = state.cluster_control_store.clone().unwrap();
        while control.raft().current_leader().await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (id, tenant) = (uuid::Uuid::from_u128(0xc9), OrgId(uuid::Uuid::from_u128(7)));
        let create = |tags: &'static str| {
            let body = format!(
                r#"{{"namespace_id":"{id:X}","tenant_id":"{}","shards":1,"compliance_tags":{tags}}}"#,
                tenant.0
            );
            let state = state.clone();
            async move { api_create_sharded_namespace(State(state), body).await.0 }
        };
        created_by_name(&state, &audit, tenant).await;
        let ignored =
            serde_json::from_str::<CreateOrgBody>(r#"{"name":"o","compliance_tags":["hipaa"]}"#);
        assert!(ignored.is_err());
        for bad in [r#""hipaa""#, r#"["hipaa","hippa"]"#, "[1]"] {
            assert_eq!(create(bad).await, StatusCode::BAD_REQUEST, "{bad}");
        }
        let misspelled = r#"["hipaa"],"compliance":["hipaa"]"#;
        assert_eq!(create(misspelled).await, StatusCode::BAD_REQUEST);
        assert_eq!(create(r#"["hipaa"]"#).await, StatusCode::CREATED);
        comps.add_namespace(kiseki_composition::namespace::Namespace {
            id: NamespaceId(id),
            tenant_id: tenant,
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: vec![],
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });

        let set = |state: &UiState, body: &str| {
            let (state, body) = (state.clone(), body.to_owned());
            async move {
                api_set_namespace_read_staleness(
                    State(state),
                    axum::extract::Path(id.to_string()),
                    body,
                )
                .await
                .0
            }
        };
        let terms = || async {
            let t = control
                .state()
                .staleness_terms(NamespaceId(id), tenant)
                .await;
            (t.preference_ms, t.has_hipaa)
        };
        assert_eq!(terms().await, (None, true));
        for bad in [
            "",
            "{}",
            r#"{"max_age_ms":1999}"#,
            r#"{"max_age_ms":10001}"#,
            r#"{"max_age_ms":"2000"}"#,
        ] {
            assert_eq!(set(&state, bad).await, StatusCode::BAD_REQUEST, "{bad}");
        }
        let mut unrecorded = state.clone();
        unrecorded.audit = Some(Arc::new(RefusingAudit) as AuditHandle);
        let three = r#"{"max_age_ms":3000}"#;
        assert_eq!(
            set(&unrecorded, three).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(terms().await, (None, true), "not recorded, not done");
        assert_eq!(set(&state, three).await, StatusCode::OK);
        assert_eq!(terms().await, (Some(3000), true));
        assert_eq!(set(&state, r#"{"max_age_ms":null}"#).await, StatusCode::OK);
        assert_eq!(terms().await, (None, true));
        assert_eq!(
            u128::from(*STALENESS_MS.end()),
            kiseki_log::member_watch::READ_CONFIRMATION_MAX.as_millis()
        );
    }

    async fn drain(state: &UiState) -> axum::http::StatusCode {
        api_drain(
            State(state.clone()),
            axum::Json(DrainBody {
                node_id: 5,
                admin: None,
            }),
        )
        .await
        .into_response()
        .status()
    }

    /// A log and a composition store holding one namespace.
    fn one_namespace(
        ns_id: kiseki_common::ids::NamespaceId,
        tenant: kiseki_common::ids::OrgId,
    ) -> (
        Arc<kiseki_log::MemShardStore>,
        Arc<kiseki_composition::composition::CompositionStore>,
    ) {
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(8));
        let log = Arc::new(kiseki_log::MemShardStore::new());
        log.create_shard(
            shard,
            tenant,
            kiseki_common::ids::NodeId(1),
            kiseki_log::ShardConfig::default(),
        );
        let comps = Arc::new(kiseki_composition::composition::CompositionStore::new());
        comps.add_namespace(kiseki_composition::namespace::Namespace {
            id: ns_id,
            tenant_id: tenant,
            shard_id: shard,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        (log, comps)
    }

    /// A change that cannot be replicated is not kept on this node either.
    #[tokio::test]
    async fn a_policy_that_cannot_be_replicated_is_not_kept() {
        let ns_id = kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(9));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let (_, comps) = one_namespace(ns_id, tenant);
        let mut state = drain_state(Arc::new(kiseki_audit::store::AuditLog::new())).await;
        state.compositions = Some(Arc::clone(&comps));
        // A log that does not have the namespace's shard.
        state.log_store = Some(Arc::new(kiseki_log::MemShardStore::new()));
        let r = api_set_namespace_size_band_pools(
            State(state),
            axum::extract::Path(ns_id.0.to_string()),
            r#"{"ec": "bulk"}"#.to_owned(),
        )
        .await;
        assert_eq!(r.0, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(comps.namespace(ns_id).unwrap().size_band_pools.ec, None);
    }

    /// The bands a change leaves alone are the tenant's configuration (I-T4):
    /// the answer does not hold them, and a body that changes none is refused.
    #[tokio::test]
    async fn a_size_band_change_does_not_read_the_other_bands() {
        use axum::extract::Path;
        use axum::http::StatusCode;
        use kiseki_common::ids::{NamespaceId, OrgId};
        let ns_id = NamespaceId(uuid::Uuid::from_u128(9));
        let (log, comps) = one_namespace(ns_id, OrgId(uuid::Uuid::from_u128(7)));
        let mut state = drain_state(Arc::new(kiseki_audit::store::AuditLog::new())).await;
        state.compositions = Some(comps);
        state.log_store = Some(log);
        let set = |body: &str| {
            let id = Path(ns_id.0.to_string());
            api_set_namespace_size_band_pools(State(state.clone()), id, body.to_owned())
        };
        assert_eq!(set(r#"{"ec": "bulk"}"#).await.0, StatusCode::OK);
        for none in ["", "{}", r#"{"typo": "x"}"#] {
            let (status, body) = set(none).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{none}");
            assert!(!body.0.to_string().contains("bulk"));
        }
        let (status, body) = set(r#"{"inline": "fast"}"#).await;
        assert_eq!(status, StatusCode::OK);
        let want = serde_json::json!({"inline": "fast"});
        assert_eq!(body.0["size_band_pools"], want);
    }

    /// I-A7, route (a): the routes that set a namespace's placement policy
    /// or create an organization, project or workload record first, in the
    /// tenant's trail, and change nothing they cannot record.
    #[tokio::test]
    async fn tenant_policy_routes_are_recorded_or_change_nothing() {
        use axum::extract::Path;
        use axum::http::StatusCode;
        use kiseki_common::ids::{NamespaceId, OrgId, SequenceNumber};
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(9));
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let (log, comps) = one_namespace(ns_id, tenant);
        let tenants = Arc::new(TenantStore::new());
        let mut state = drain_state(Arc::new(RefusingAudit)).await;
        state.compositions = Some(Arc::clone(&comps));
        state.log_store = Some(log);
        state.tenants = Some(Arc::clone(&tenants));

        let bands = |s: &UiState| {
            api_set_namespace_size_band_pools(
                State(s.clone()),
                Path(ns_id.0.to_string()),
                r#"{"ec": "bulk"}"#.to_owned(),
            )
        };
        let tiers = |s: &UiState| {
            api_set_namespace_tier_policy(
                State(s.clone()),
                Path(ns_id.0.to_string()),
                r#"{"tier_policy": [{"tier": "fast", "quota_bytes": 5}]}"#.to_owned(),
            )
        };
        let org = |s: &UiState| {
            api_create_org(
                State(s.clone()),
                axum::Json(CreateOrgBody { name: "a".into() }),
            )
        };

        // Refused by the audit log, and with no audit log at all.
        let mut without = state.clone();
        without.audit = None;
        for s in [&state, &without] {
            assert_eq!(bands(s).await.0, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(tiers(s).await.0, StatusCode::SERVICE_UNAVAILABLE);
            let r = org(s).await.into_response().status();
            assert_eq!(r, StatusCode::SERVICE_UNAVAILABLE);
        }
        let ns = comps.namespace(ns_id).unwrap();
        assert_eq!(ns.size_band_pools.ec, None);
        assert_eq!(ns.tier_policy.len(), 0);
        assert!(tenants.list_orgs().is_empty());

        state.audit = Some(Arc::clone(&audit) as AuditHandle);
        assert_eq!(bands(&state).await.0, StatusCode::OK);
        assert_eq!(tiers(&state).await.0, StatusCode::OK);
        let ns = comps.namespace(ns_id).unwrap();
        assert_eq!(ns.size_band_pools.ec.as_deref(), Some("bulk"));
        assert_eq!(ns.tier_policy.len(), 1, "{ns:?}");
        let trail = |t: Option<OrgId>| -> Vec<String> {
            audit
                .query(&AuditQuery {
                    tenant_id: t,
                    from: SequenceNumber(0),
                    limit: 20,
                    event_type: None,
                })
                .into_iter()
                .map(|e| e.description.into_string())
                .collect()
        };
        let seen = trail(Some(tenant));
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert!(
            seen[0].contains("size-band") && seen[0].contains("bulk"),
            "{seen:?}"
        );
        assert!(
            seen[2].contains("tier policy") && seen[2].contains("fast"),
            "{seen:?}"
        );
        for pair in seen.chunks(2) {
            assert!(pair[0].ends_with(": requested"), "{seen:?}");
            assert!(pair[1].ends_with(": applied"), "{seen:?}");
        }

        // A creation, then what belongs to it, in the new tenant's trail.
        let created = org(&state).await.into_response().status();
        assert_eq!(created, StatusCode::CREATED);
        let org_id = tenants.list_orgs()[0].id.clone();
        let r = api_create_project(
            State(state.clone()),
            axum::Json(CreateProjectBody {
                org_id: org_id.clone(),
                name: "p".into(),
            }),
        )
        .await;
        assert_eq!(r.into_response().status(), StatusCode::CREATED);
        let owner = OrgId(uuid::Uuid::parse_str(&org_id).unwrap());
        let of = |rpc: &str| {
            let n = trail(Some(owner));
            n.iter().filter(|d| d.starts_with(rpc)).count()
        };
        assert_eq!((of("CreateOrganization"), of("CreateProject")), (2, 2));
    }

    /// A namespace created over HTTP, and one that maintenance mode refuses,
    /// are both in the tenant's trail (I-A7).
    #[tokio::test]
    async fn a_namespace_creation_or_refusal_is_recorded() {
        use axum::http::StatusCode;
        use kiseki_common::ids::{OrgId, SequenceNumber};
        let owner = OrgId(uuid::Uuid::from_u128(7));
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let tenants = Arc::new(TenantStore::new());
        let namespaces = Arc::new(kiseki_control::namespace::NamespaceStore::new());
        let quota = kiseki_common::tenancy::Quota {
            capacity_bytes: 0,
            iops: 0,
            metadata_ops_per_sec: 0,
        };
        let org_id = owner.0.to_string();
        tenants
            .create_org(kiseki_control::tenant::Organization {
                id: org_id.clone(),
                name: "o".into(),
                compliance_tags: vec![],
                dedup_policy: kiseki_common::tenancy::DedupPolicy::TenantIsolated,
                compression_enabled: false,
                quota,
            })
            .unwrap();
        tenants
            .create_project(kiseki_control::tenant::Project {
                id: "p".into(),
                org_id: org_id.clone(),
                name: "p".into(),
                compliance_tags: vec![],
                quota,
            })
            .unwrap();
        tenants
            .create_workload(kiseki_control::tenant::Workload {
                id: "w".into(),
                org_id,
                project_id: "p".into(),
                name: "w".into(),
                quota,
            })
            .unwrap();
        let mut state = drain_state(Arc::clone(&audit) as AuditHandle).await;
        state.tenants = Some(tenants);
        state.namespaces = Some(Arc::clone(&namespaces));
        let create = || async {
            let body = CreateNamespaceBody {
                workload_id: "w".into(),
                name: "n".into(),
            };
            let r = api_create_namespace(State(state.clone()), axum::Json(body)).await;
            r.into_response().status()
        };
        assert_eq!(create().await, StatusCode::CREATED);
        namespaces.set_read_only(true);
        assert_eq!(create().await, StatusCode::CONFLICT);
        let trail = audit.query(&AuditQuery {
            tenant_id: Some(owner),
            from: SequenceNumber(0),
            limit: 20,
            event_type: None,
        });
        let n = trail
            .iter()
            .filter(|e| e.description.starts_with("CreateNamespace"))
            .count();
        assert_eq!(n, 4, "both, requested and answered: {trail:?}");
    }

    async fn tenant_audit_query(state: UiState) -> axum::http::StatusCode {
        let params: AuditQueryParams = serde_json::from_value(serde_json::json!({
            "tenant": uuid::Uuid::from_u128(7).to_string(),
            "local_only": true,
        }))
        .expect("params");
        api_audit_query(State(state), Query(params))
            .await
            .into_response()
            .status()
    }

    /// An `AuditLog` that reports itself replicated, as `ReplicatedAudit`
    /// does.
    struct Replicated(kiseki_audit::store::AuditLog);

    impl AuditOps for Replicated {
        fn append(&self, e: kiseki_audit::AuditEvent) {
            self.0.append(e);
        }
        fn is_replicated(&self) -> bool {
            true
        }
        fn query(&self, q: &AuditQuery) -> Vec<kiseki_audit::AuditEvent> {
            self.0.query(q)
        }
        fn query_told(&self, q: &AuditQuery) -> (Vec<kiseki_audit::AuditEvent>, u64) {
            (self.0.query(q), 1000)
        }
        fn tip(&self, t: Option<kiseki_common::ids::OrgId>) -> kiseki_common::ids::SequenceNumber {
            self.0.tip(t)
        }
        fn total_events(&self) -> usize {
            self.0.total_events()
        }
        fn tenant_export(&self, t: kiseki_common::ids::OrgId) -> Vec<kiseki_audit::AuditEvent> {
            self.0.tenant_export(t)
        }
    }

    async fn cluster_audit_query(state: UiState) -> serde_json::Value {
        let params: AuditQueryParams =
            serde_json::from_value(serde_json::json!({})).expect("params");
        let resp = api_audit_query(State(state), Query(params))
            .await
            .into_response();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&body).expect("json")
    }

    /// `I-A8`: a reader who finds nothing is told that something may have been there.
    #[tokio::test]
    async fn a_reader_is_told_what_has_been_removed() {
        let state = drain_state(Arc::new(Replicated(kiseki_audit::store::AuditLog::new()))).await;
        let told = cluster_audit_query(state.clone()).await;
        assert_eq!(
            (&told["events"], &told["removed_before_ms"]),
            (&serde_json::json!([]), &1000.into())
        );
        let params = || serde_json::from_value(serde_json::json!({})).expect("params");
        let page = |state| fragment_audit_table(State(state), Query(params()));
        let body = |r: axum::response::Response| axum::body::to_bytes(r.into_body(), usize::MAX);
        let shown = body(page(state).await.into_response()).await.expect("body");
        assert!(String::from_utf8_lossy(&shown).contains("days ago may have been removed"));
        let kept = drain_state(Arc::new(kiseki_audit::store::AuditLog::new())).await;
        let shown = body(page(kept).await.into_response()).await.expect("body");
        assert!(!String::from_utf8_lossy(&shown).contains("removed"));
        let day = kiseki_audit::operations::limits::DAY_MS;
        let text = removed_before(day, 3 * day + 5).expect("told");
        assert!(text.contains("more than 2 days ago"), "{text}");
    }

    /// D29a 2d-3c (2d-1 review F2): over the replicated log the cluster
    /// view is this replica; it does not fan out, which would show each
    /// record once per node. A per-node log still fans out.
    #[tokio::test]
    async fn the_replicated_log_is_not_fanned_out() {
        let replicated =
            drain_state(Arc::new(Replicated(kiseki_audit::store::AuditLog::new()))).await;
        assert_eq!(cluster_audit_query(replicated).await["aggregated"], false);
        let per_node = drain_state(Arc::new(kiseki_audit::store::AuditLog::new())).await;
        assert_eq!(cluster_audit_query(per_node).await["aggregated"], true);
    }

    /// D29d(d), route (a): an opted-in cross-tenant audit read whose record
    /// the log refuses is not served; with a working log it is recorded in
    /// the tenant's shard.
    #[tokio::test]
    async fn a_cross_tenant_audit_read_the_log_cannot_record_is_refused() {
        let mut refused = drain_state(Arc::new(RefusingAudit)).await;
        refused.auth.audit_cross_tenant_read = true;
        assert_eq!(
            tenant_audit_query(refused).await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );

        let log = Arc::new(kiseki_audit::store::AuditLog::new());
        let mut ok = drain_state(Arc::clone(&log) as AuditHandle).await;
        ok.auth.audit_cross_tenant_read = true;
        assert_eq!(tenant_audit_query(ok).await, axum::http::StatusCode::OK);
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        assert_eq!(log.tenant_export(tenant).len(), 1);
    }

    /// Adversary 2026-12-19: cancelling a drain on a node the cluster does
    /// not have is refused, and records nothing.
    #[tokio::test]
    async fn cancelling_a_drain_on_an_unknown_node_is_refused() {
        let log = Arc::new(kiseki_audit::store::AuditLog::new());
        let state = drain_state(Arc::clone(&log) as AuditHandle).await;
        let status = api_drain_cancel(
            State(state),
            axum::Json(DrainBody {
                node_id: 99,
                admin: None,
            }),
        )
        .await
        .into_response()
        .status();
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(log.total_events(), 0);
    }

    /// The claimed operator name is capped before it reaches a record.
    #[test]
    fn a_claimed_operator_name_is_capped() {
        let long = "m".repeat(10_000);
        let (_, claimed) = http_admin_actor(&crate::web::auth::AuthConfig::default(), Some(&long));
        assert!(
            claimed.len() < 2 * MAX_CLAIMED_OPERATOR_CHARS,
            "{}",
            claimed.len()
        );
    }

    /// D29d(d), route (a), for I-N6: a drain the audit log cannot record
    /// is not started; with a working log it is recorded before and after.
    #[tokio::test]
    async fn a_drain_the_audit_log_cannot_record_is_not_started() {
        let refused = drain_state(Arc::new(RefusingAudit)).await;
        assert_eq!(
            drain(&refused).await,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let ctl = refused.cluster_control.as_ref().expect("ctl");
        assert!(
            ctl.draining_nodes().await.is_empty(),
            "the unrecorded drain took effect"
        );

        let log = Arc::new(kiseki_audit::store::AuditLog::new());
        let ok = drain_state(Arc::clone(&log) as AuditHandle).await;
        assert_eq!(drain(&ok).await, axum::http::StatusCode::ACCEPTED);
        let ctl = ok.cluster_control.as_ref().expect("ctl");
        assert!(ctl
            .draining_nodes()
            .await
            .contains(&kiseki_common::ids::NodeId(5)));
        let descs: Vec<String> = log
            .query(&kiseki_audit::store::AuditQuery {
                tenant_id: None,
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 10,
                event_type: None,
            })
            .into_iter()
            .map(|e| e.description.into_string())
            .collect();
        assert!(
            descs[0].starts_with("node 5: Active -> Draining: requested"),
            "{descs:?}"
        );
        assert!(
            descs[1].starts_with("node 5: Active -> Draining: applied"),
            "{descs:?}"
        );
    }
}
