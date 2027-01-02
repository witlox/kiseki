# REST and Admin API

What each storage node answers over HTTP, at `KISEKI_METRICS_ADDR` (`0.0.0.0:9090`). **It is not encrypted**: tokens and answers can be read on the way. Keep it in a network of its own, or behind a proxy with TLS.

S3 is another port: [S3](../clients/s3.md). Nearly everything that changes something goes [over gRPC](../develop/grpc.md), with a certificate; the command for it is [`kiseki-admin`](cli.md#kiseki-admin).

## Who may ask

Send a token as `Authorization: Bearer <token>`.

| Paths | Token |
|---|---|
| `/health`, `/metrics` | none |
| `/cluster/info`, `/cluster/shards/…` | `KISEKI_CLIENT_TOKEN` or `KISEKI_ADMIN_TOKEN` of the server |
| `/admin/…`, and `/ui` on a cluster without TLS | `KISEKI_ADMIN_TOKEN` of the server |

| Answer | |
|---|---|
| 401 | no token |
| 403 | the wrong one |
| 503 | the server has none configured |

The server sees a token and not who has it. Whoever has the admin's token is every admin, so give it to few.

`KISEKI_ADMIN_AUTH_DISABLED=true` and `KISEKI_CLUSTER_INFO_PUBLIC=true` open these paths to everybody. The first is for one machine only, and production refuses it: it lets everybody who reaches the port do what an administrator can do here. See [Settings](settings.md#access-over-http-and-development).

```bash
curl -H "Authorization: Bearer $KISEKI_ADMIN_TOKEN" http://node1.example.com:9090/admin/topology/shards
```

## Without a token

| | |
|---|---|
| `GET /health` | `200 OK` once the node has the system key, 503 with the reason before. It does not look at shards or disks |
| `GET /metrics` | [Metrics](../operate/monitoring.md#metrics) in the text format of Prometheus |

## The cluster

| | |
|---|---|
| `GET /cluster/info` | The node that answers (`node_id`, `s3_addr`, `nfs_addr`, `metrics_addr`), the other nodes (`peers`), and which node leads which shard (`shards`). `shards` is empty as long as the node does not know |
| `GET /cluster/shards/{shard_id}/leader` | One shard, as this node sees it |

The second one has these fields:

| Field | |
|---|---|
| `leader_id` | The node that leads, or `null` |
| `voters`, `raft_members` | The nodes that have a vote, and all that have the shard |
| `voters_change` | `true` while a change of the voters is half made. **Stop no other node until it is `false`**: the shard still needs most of its old voters too. At a node that came back with an empty disk it is `true` until that node has caught up with its own return |
| `state` | The state of the shard |
| `last_committed_seq`, `hydrator_applied_seq` | How far the log is, and how far this node has followed. [Has it caught up?](../operate/nodes.md#has-it-caught-up) |
| `composition_hydrator_halted` | `true`: this node no longer follows |
| `small_objects_missing_upto`, `small_objects_fetched` | Small files that a node that came back still fetches |
| `gc_boundary`, `raft_log_purged_index`, `raft_log_last_index` | What is left of the log |

## Reading, for administrators

| | |
|---|---|
| `GET /admin/cluster` | Sums over all nodes, and how many are well |
| `GET /admin/nodes` | Each node and its numbers; `says` is `well`, `no_master_key` or `nothing` |
| `GET /admin/history?hours=3` | The same over time, from memory: 3 hours |
| `GET /admin/events?severity=&category=&hours=3&limit=100` | `{"count": N, "events": […]}`. A node makes one each time another stops to answer, answers without its master key, or is well again |
| `GET /admin/topology/shards`, `/admin/topology/forwarding` | Shards and who leads them; requests that were sent on |
| `GET /admin/pools` | Pools and disks |
| `GET /admin/storage/cluster-capacity` | Room for metadata. The number of files is that of the node with the least |
| `GET /admin/storage/compactor` | The backlog of a compactor. Nothing fills it in |
| `GET /admin/keys/status` | The system keys that the node has, by number |
| `GET /admin/drains` | Which nodes are being taken out |
| `GET /admin/config` | The settings that the node took |
| `GET /admin/audit/query?event_type=&tenant=&limit=200&from=1` | The [audit log](cli.md#audit-query) |
| `GET /admin/whoami` | How the server sees who asks |

The first four were under `/ui/api/` until version 2026.43. `/ui` is the [web page](../operate/dashboard.md): here on a cluster without TLS only, else at `KISEKI_UI_ADDR`.

### Reads of a tenant's data

`GET /admin/composition/{id}?access_request=<id>` returns the record of an object of a tenant. It needs a request made with [`kiseki-admin access request`](cli.md#access)
that the tenant's admin approved, and whose time is not over.

- The node cannot check that it was this admin who asked.
- Without an approval the answer is 403. One that was given at another node may need a moment to reach this one.
- An object of another tenant is answered with 404, as one that does not exist.
- An approval for one bucket holds for that bucket and its objects.
- The look is in the tenant's audit log before it is answered. If it cannot be recorded the answer is 503.

With `KISEKI_AUDIT_CROSS_TENANT_READ=true` on the server, which is for development, the approval may be left out. The look is still recorded.

## Changing, for administrators

The first two are taken only by the node that leads the control plane; another one answers 421. The command for them is [`kiseki-admin topology`](cli.md#topology), which also says what the values mean.

In the last two `{id}` has to be the id, not the name.

| `POST` | Body |
|---|---|
| `/admin/topology/namespaces` | `{"namespace_id": "<name>", "tenant_id": "<uuid>", "shards": 1, "compliance_tags": ["hipaa"], "tier_policy": [{"tier": "fast"}], "size_band_pools": {"inline": "…", "replicated": "…", "ec": "…"}}`. All but the first two can be left out. 409: it is there, and nothing was changed |
| `/admin/topology/namespaces/{id}/read-staleness` | `{"max_age_ms": 2000}`, to 10000, or `null` for the default |
| `/admin/topology/namespaces/{id}/tier-policy` | `{"tier_policy": [{"tier": "fast"}, {"tier": "bulk"}]}` |
| `/admin/topology/namespaces/{id}/size-band-pools` | `{"inline": "…", "replicated": "…", "ec": "…"}`, one of them at least. An empty text goes back to the default |

Each is in the audit log, but not who it was.

## Only for tests

`/admin/test/…` are there only with `KISEKI_ENABLE_TEST_KNOBS=1`, which production refuses.
