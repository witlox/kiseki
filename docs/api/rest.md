# REST & Admin API

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

The `kiseki-server` binary runs an HTTP server (axum) on
`KISEKI_METRICS_ADDR`, default `0.0.0.0:9090`. It serves health checks,
Prometheus metrics, an admin dashboard and an admin JSON API.

## Authentication tiers

| Tier | Routes | Requirement |
|---|---|---|
| Open | `/health`, `/metrics`, `/ui/logo` | None |
| Cluster-info | `/cluster/info`, `/cluster/shards/{shard_id}/leader` | `Authorization: Bearer` with `KISEKI_ADMIN_TOKEN` or `KISEKI_CLIENT_TOKEN`; open when `KISEKI_CLUSTER_INFO_PUBLIC=true` |
| Admin | every `/ui/*` route except `/ui/logo`, and every `/admin/*` route | `Authorization: Bearer <KISEKI_ADMIN_TOKEN>`; open when `KISEKI_ADMIN_AUTH_DISABLED=true` |

The admin tier is on by default. If neither `KISEKI_ADMIN_TOKEN` nor
`KISEKI_ADMIN_AUTH_DISABLED=true` is set, admin routes answer with a
misconfiguration error. The `kiseki-admin` and `kiseki-client` CLIs send
no token, so against a server with admin auth enabled their admin-tier
commands fail (see [CLI](cli.md)).

---

## Health and metrics

### GET /health

Liveness probe. **Response**: `200 OK` with body `OK`.

### GET /metrics

Prometheus text-format metrics. Examples registered by
`crates/kiseki-server/src/metrics.rs`:

- Gateway: `kiseki_gateway_requests_total`, `kiseki_gateway_request_duration_seconds`
- Raft: `kiseki_raft_entries_total`, `kiseki_raft_commit_latency_seconds`
- Chunks: `kiseki_chunk_read_bytes_total`, `kiseki_chunk_write_bytes_total`
- Pools and devices: `kiseki_pool_capacity_total_bytes`, `kiseki_pool_capacity_used_bytes`, `kiseki_pool_device_errors_total`
- Transport: `kiseki_transport_connections_active`, `kiseki_transport_connections_idle`
- Keys: `kiseki_key_rotation_total`, `kiseki_crypto_shred_total`
- Admin: `kiseki_storage_admin_calls_total{rpc,outcome}`

---

## Admin dashboard

### GET /ui

HTML admin dashboard with HTMX live polling (admin tier). It polls the
JSON and fragment endpoints below.

---

## JSON API endpoints (admin tier)

### GET /ui/api/cluster

Cluster-wide summary aggregated from all nodes.

### GET /ui/api/nodes

Known nodes with per-node metrics.

### GET /ui/api/history

Metric time series for charting.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `hours` | float | 3 | Hours of history to return |

**Response**: JSON object with `hours` and a `points` array.

### GET /ui/api/events

Filtered event log.

| Parameter | Type | Default | Description |
|---|---|---|---|
| `severity` | string | (all) | `info`, `warning`, `error`, `critical` |
| `category` | string | (all) | `node`, `shard`, `device`, `tenant`, `security`, `admin` |
| `hours` | float | 3 | Hours to look back |
| `limit` | integer | 100 | Maximum events returned, newest first |

**Response**: JSON object `{"count": N, "events": [...]}`.

---

## Operations endpoints (admin tier)

> **Warning** — these three endpoints are **no-ops**. Each one records an
> "admin" event in the dashboard event log and returns
> `{"status":"ok","message":…}`. Nothing else happens: maintenance mode is
> not set, shards stay writable, and no backup or scrub runs. Recorded in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) §2.

| Endpoint | Body | What ships | Specified behaviour |
|---|---|---|---|
| `POST /ui/api/ops/maintenance` | `{"enabled": bool}` | Logs "Maintenance mode enabled/disabled" | Shards read-only; writes rejected with a retriable error (I-O6) |
| `POST /ui/api/ops/backup` | ignored | Logs "Backup requested" | Backup per ADR-016 |
| `POST /ui/api/ops/scrub` | ignored | Logs "Scrub requested" | Integrity scrub with automatic repair |

Working equivalents:

- Per-shard maintenance: `kiseki-storage shards maintenance <id> on`
  (gRPC `SetShardMaintenance`).
- Scrub: `kiseki-storage scrub` (gRPC `TriggerScrub`).
- Snapshots: `kiseki-admin snapshot create`, which uses
  `/admin/snapshots` and requires `KISEKI_BACKUP_BACKEND`.

---

## HTMX fragment endpoints (admin tier)

| Endpoint | Description |
|---|---|
| `GET /ui/fragment/cluster-cards` | Cluster status summary cards |
| `GET /ui/fragment/node-table` | Node list table rows |
| `GET /ui/fragment/chart-data` | Chart data for metrics graphs |
| `GET /ui/fragment/alerts` | Active alerts and warnings |
| `GET /ui/fragment/pools-table` | Pools table |
| `GET /ui/fragment/tenants-table` | Tenants table |
| `GET /ui/fragment/audit-table` | Audit events table |

---

## Other routes

Used by `kiseki-admin` and native clients; request and response shapes
are not documented here.

- Cluster-info tier: `GET /cluster/info`,
  `GET /cluster/shards/{shard_id}/leader`. In the latter, `voters_change` is
  true while a change of the shard's voters is half made: stop no other
  node until it is false, because the shard still needs a majority of its
  old voters as well. After a node came back with an empty disk ask that
  node: it is true there until the node has got as far as its return, and
  while it does not know of any voter yet.
  Before that `voters` are those from before the loss.
- Admin tier:
  - `/admin/whoami`, `/admin/config`
  - `/admin/audit/query`
  - `/admin/composition/{composition_id}`
  - `/admin/drains`, `/admin/drains/cancel`
  - `/admin/keys/status`, `/admin/keys/rotate`, `/admin/keys/shred`
    (the last two answer 501 and do nothing; #367, D26a-iii)
  - `/admin/pools`, `/admin/probe`
  - `/admin/snapshots`, `/admin/snapshots/restore`
  - `/admin/storage/compactor`, `/admin/storage/devices[/evacuate|/cancel|/remove]`,
    `/admin/storage/pools[/create|/rebalance|/{pool}]`
  - `/admin/tenants/orgs|projects|workloads|namespaces|describe|delete`
  - `/admin/topology/shards[/split|/merge]`, `/admin/topology/forwarding`
  - `/admin/topology/namespaces` (with `compliance_tags`), `/admin/topology/namespaces/{ns}/read-staleness` (`max_age_ms`: 2000 to 10000, or `null`)
- Test-only knobs under `/admin/test/*`, active only with
  `KISEKI_ENABLE_TEST_KNOBS=1`. A production node refuses to start with it.

### Reads of a tenant's data

`GET` on `/admin/tenants/projects`, `/workloads`, `/namespaces`, on
`/admin/tenants/describe` for anything but an organization, and on
`/admin/composition/{id}` returns a tenant's data. Each needs
`?access_request=<id>`: a request made with `ControlService.RequestAccess`
that the tenant's admin approved and whose window is still open.

- Without one the answer is `403`. An approval taken on another node may need a
  moment to reach this one.
- Lists hold the approving tenant's rows only. Another tenant's object is
  answered `404`, as a missing one is.
- An approval for one namespace reaches that namespace and its objects.
- The read is recorded in the tenant's audit trail before it is answered. If it
  cannot be recorded the answer is `503`.

On a server with `KISEKI_AUDIT_CROSS_TENANT_READ=true`, a development opt-in,
the request may be left out. Lists then need `?tenant=<org id>`. The read is
still recorded.
