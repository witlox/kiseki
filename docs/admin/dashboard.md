# The web page

Each storage node has a web page for operators. It shows how the cluster is. It
changes nothing: where something can be done, it shows the `kiseki-admin`
command to copy.

The page comes from the `kiseki-server` binary. It has one script and one style
sheet, and the browser asks no other server for anything.

---

## Where it is

| Cluster | Address | Who gets in |
|---------|---------|-------------|
| With TLS | `https://<node>:<port>/ui`, at the address in `KISEKI_UI_ADDR` of that node | Whoever shows a certificate of a cluster admin or an SRE |
| Without TLS (development only) | `http://<node>:9090/ui`, at `KISEKI_METRICS_ADDR` | As for `/admin/*`, see [below](#authenticating-to-the-admin-tier) |

On a cluster with TLS there is no page unless you set `KISEKI_UI_ADDR`. The node
says so once in its log when it starts. The metrics port then answers 404 to all
of `/ui`.

```bash
KISEKI_UI_ADDR=0.0.0.0:9443
```

Use the same port on every node: the links from one node to another expect it.
Open the port to the network of the operators only.

On a cluster without TLS the page says at the top that there are no
certificates. A browser cannot send a token by itself, so there the page is of
use only with `KISEKI_ADMIN_AUTH_DISABLED=true`.

## Signing in

Signing in is showing a certificate. There is no password, no cookie and no
token. The certificate is the one that you use with `kiseki-admin`:

| `OU` in the certificate | Role | Panels |
|-------------------------|------|--------|
| `admin` | Cluster admin | All |
| `sre-on-call` | SRE on call | Health, Nodes and drains, Devices and pools, Shards |
| `sre-incident-response` | SRE of incident response | The same as an SRE on call |

Everybody else is refused with 403, a tenant's admin and a node too, and the
connection is closed. Without a
certificate of the cluster's authority, or with one that has expired or is on
the revocation list (`KISEKI_CRL_PATH`), there is no connection at all. A node
reads that list when it starts, as it does for gRPC.

A node serves 256 connections of admins and SREs at a time. From one address it
takes 16 at a time that are in the TLS handshake or belong to somebody who is
refused. Once a minute at most the log has a line with how many connections were
turned away. Each of them is there at the level `debug`.

### A certificate for the browser

A browser takes the certificate and its key as one file:

```bash
openssl pkcs12 -export -in admin.pem -inkey admin.key \
  -name "kiseki admin" -out kiseki-admin.p12
```

`openssl` asks for a password, which the browser asks for again when you import
the file. Import it:

- Firefox: Settings, "View Certificates", "Your Certificates", "Import".
- Chromium and Chrome: Settings, "Manage certificates", "Your certificates",
  "Import".

Import the cluster's CA (`ca.pem`) as an authority that may identify websites,
or the browser warns about the certificate of the node. That certificate has to
name the host that you type into the address bar.

Delete `kiseki-admin.p12` when you have imported it: it has your private key.
To sign out, close the browser. To take the access away from somebody, revoke
the certificate and restart the nodes.

---

## What the panels show

Each panel says from which node it was read, and when. What another node has said
before that has its age in its row. A panel is read again every
5 seconds, but not while the window is hidden or while you select text in it. If
the node does not answer, the page says so and what is left of it turns grey.

What cannot be told is "not known", with the reason. Some of it only the node
that leads the control plane knows; then there is a link to that node.

| Panel | Shows | Of |
|-------|-------|----|
| Health | What needs somebody, all nodes, requests and bytes of the last three hours, events | All nodes |
| Nodes and drains | Which nodes answer, drain or are out, what a drain waits for, which nodes are to be forced out | The cluster |
| Devices and pools | Devices with their state and how far an evacuation is, pools, the last 50 repairs | This node, with links to the others |
| Shards | Range of keys, leader, voters (not the nodes that only have a copy), whether a shard is in maintenance, when shards are split and merged by themselves | Shards on this node |
| Tenants and quotas | Id, name and tags of each tenant, and its ceilings | The cluster |
| Keys | The epochs of the system master key, and what is left of old ones that are being retired, as the keyservers said it last | This node, and each node's count |
| Audit | The last 50 records of the system, records that wait for a tenant's receiver, how long records are kept | The cluster, as this node has it |
| Holds | Retention holds | The cluster |

Nothing in it is a tenant's own. There are no names of buckets or objects, no
records of a tenant, and not how much of its quota a tenant uses. A hold that was
set by the name of a bucket is shown without the name, and so is its audit record.

### Health

What needs somebody is one of these:

- A node does not answer, or it has no system master key yet and so serves no data.
- A node answers and gives no figures, so that what else it lacks is not known.
- A node has not been asked yet, because the one you look at has just started.
- The memory of a node is open to others, if its version reports that.
- A node has little or no room left for metadata.
- The data devices of a node are 85 % full or more.
- Metadata or small files are on the disk of the system.
- The cluster or a shard is in maintenance.

The requests are those over S3 only. NFS and the native protocol are not counted.

The number of files that fit is that of the node with the least room for
metadata, because every node has the metadata of all files. It is not there while
a node gives no figures, or is over its soft limit. Nor do the charts have a point from that time.

An event is noted when a node stops to answer, answers without a master key, or
is well again. Each node keeps its own events in memory, and loses them when it
is restarted.

### How a node knows of the others

Each node asks all others for `/health` and `/metrics` every 10 seconds. It knows
them from `KISEKI_RAFT_PEERS`, and asks at the port of its own
`KISEKI_METRICS_ADDR`, or at `KISEKI_METRICS_PORT` if that is set. A node is well
only if `/health` answers 200. What a node said before it fell silent is not
shown. A node that is out for good and silent is not in the list.

These answers come over plain HTTP, on a cluster with TLS too. Whoever can change
what goes over that network can make a node look well. So keep the metrics port on
a network that you trust.

For alerts and a longer history use Prometheus and Grafana, see
[Monitoring](monitoring.md).

---

## The same as JSON

The metrics port has this for scripts, and `kiseki-admin status`, `nodes`,
`capacity`, `history` and `events` read it:

| Endpoint | Gives |
|----------|-------|
| `/admin/cluster` | The sum over all nodes, and how many are well |
| `/admin/nodes` | Each node with its metrics, and in `says` whether it is `well`, has `no_master_key`, or says `nothing` |
| `/admin/history` | The last three hours, or `?hours=1` |
| `/admin/events` | The events, newest first; see [REST](../api/rest.md#get-adminevents) |

Until 2027-01-02 these were under `/ui/api/`.

---

## Authenticating to the admin tier

The JSON on the metrics port is for whoever has a token (ADR-008 rev 2
§"Authorization"). The web page of a cluster with TLS takes no token.

Configure tokens on each `kiseki-server` via environment variables:

| Env var | Purpose | Default |
|---------|---------|---------|
| `KISEKI_ADMIN_TOKEN` | Bearer token accepted by `/admin/*`, and by `/ui` on a cluster without TLS. Also accepted on `/cluster/info`. | unset → admin auth misconfigured (503) |
| `KISEKI_CLIENT_TOKEN` | Bearer token accepted ONLY on `/cluster/info` (clients bootstrapping topology). | unset → only the admin token works |
| `KISEKI_ADMIN_AUTH_DISABLED` | `true` opts out of it (local dev only). | `false` |
| `KISEKI_CLUSTER_INFO_PUBLIC` | `true` opts out of `/cluster/info` auth (LB probes, public topology). | `false` |

Present the token as a Bearer header:

```bash
# As an admin operator (/admin/* and /cluster/info):
curl -H "Authorization: Bearer $KISEKI_ADMIN_TOKEN" \
     http://node1:9090/admin/topology/shards

# As a client doing topology bootstrap (only /cluster/info):
curl -H "Authorization: Bearer $KISEKI_CLIENT_TOKEN" \
     http://node1:9090/cluster/info
```

Responses:

- `200 OK` — token accepted, handler ran.
- `401 Unauthorized` — `Authorization: Bearer …` header missing or empty.
- `403 Forbidden` — Bearer present but token doesn't match the tier's ACL.
- `503 Service Unavailable` — server has no token configured AND no
  override flag set. Operator must set `KISEKI_ADMIN_TOKEN` (or
  `KISEKI_CLIENT_TOKEN` for `/cluster/info`) or the corresponding
  override flag.

Tokens are compared in constant-time over the bytes; the secrets
should be at least 32 random bytes (`openssl rand -hex 32`).

### Dev / compose deployments

`docker-compose.yml` and `docker-compose.3node.yml` set
`KISEKI_ADMIN_AUTH_DISABLED=true` and `KISEKI_CLUSTER_INFO_PUBLIC=true`
so the e2e suite and the BDD ClusterHarness can drive the spawned
servers without managing tokens. Production deployments leave both
unset.
