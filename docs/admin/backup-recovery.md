# Backup & Recovery

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

This page states what ships today, then what is specified but not
built. Read the warnings before relying on any of it.

> **Warning — backups capture no data.** Both snapshot paths build the
> archive from an empty shard list: the gRPC `AdminService.CreateSnapshot`
> uses `EmptyShardProvider` (`kiseki-server/src/admin_grpc.rs`), and the
> HTTP path behind `kiseki-admin snapshot create` calls
> `create_snapshot(&[])` (`kiseki-server/src/web/admin_extra.rs`). A
> snapshot "succeeds" and contains a manifest and an empty tarball.
> `kiseki-admin backup` and the dashboard **Backup** button do even
> less: they only log an event. Recorded as #8 in
> [`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

> **Warning — there is no cross-site disaster recovery.** Federated
> async replication (ADR-016) is specified, not implemented: the
> replication types in `kiseki-control/src/replication.rs` have no
> caller, and nothing in `kiseki-server` starts a federation stream.
> Within one cluster, Raft and chunk replication are the only
> redundancy.

---

## What ships today

### Backup manager configuration

The backup manager is enabled only when `KISEKI_BACKUP_BACKEND` is set
(`kiseki-server/src/config.rs`):

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_BACKUP_BACKEND` | (unset — backups disabled) | `fs` or `s3`. Any other value is ignored with a warning. |
| `KISEKI_BACKUP_DIR` | — | Target directory; required for `fs`. |
| `KISEKI_BACKUP_S3_ENDPOINT`, `_REGION`, `_BUCKET`, `_ACCESS_KEY`, `_SECRET_KEY` | — | All five required for `s3`. |
| `KISEKI_BACKUP_RETENTION_DAYS` | `7` | Snapshots older than this are deleted by the cleanup task. |
| `KISEKI_BACKUP_INCLUDE_DATA` | `false` | Include per-shard data blobs, not only metadata. |
| `KISEKI_BACKUP_CLEANUP_INTERVAL_SECS` | `86400` | How often the cleanup task runs. |

There is no automatic backup schedule and no maximum-count limit; the
only automatic action is age-based cleanup.

### Commands

```bash
kiseki-admin snapshot create [--note "pre-upgrade"]   # POST /admin/snapshots
kiseki-admin snapshot list                            # GET  /admin/snapshots
kiseki-admin snapshot restore <snapshot-id>           # POST /admin/snapshots/restore
```

Without `KISEKI_BACKUP_BACKEND` the HTTP endpoints return
`503` (`backups not configured`) for create and restore, and list returns
`{"available": false}`.

- **create** — writes `<snapshot_id>/manifest.json` and
  `<snapshot_id>/snapshot.tar` to the backend. Today the tarball holds
  no shards (see the warning).
- **list** — lists snapshots in the backend.
- **restore** — reads and unpacks the archive and reports
  `shards_restored`. It does **not** write anything back into the
  running cluster.

There is no `kiseki-server backup …` subcommand.

### Manual cold copy (the only backup that captures data)

Until snapshots capture shard state, the only way to back up a node's
data is an offline copy of its stores:

1. Stop `kiseki-server` on the node (`systemctl stop kiseki-server`), so
   no fjall database has a concurrent writer.
2. Copy `$KISEKI_DATA_DIR` **and** every path listed in
   `$KISEKI_DATA_DIR/kiseki-tier-paths.json` — the ADR-049 resolver may
   have placed the small-object, intent, composition and chunk-metadata
   stores outside the data directory. Each store is a fjall database (a
   directory tree); copy it recursively (`tar` / `rsync -a`), never a
   single file.
3. If chunks live on a file-backed device, `chunks/data.dev` is inside
   the data directory; raw block devices (`KISEKI_RAW_DEVICES`) must be
   imaged separately.
4. Start the node again.

This copy is node-local and crash-consistent only for that node. It has
not been tested as a restore path for a cluster; treat restoring it as
an expert procedure.

---

## Recovery procedures

### Single node failure (multi-node cluster)

1. The Raft groups the node belonged to elect a new leader if it led
   any of them.
2. The cross-node scrub scheduler (`kiseki-chunk-cluster`, started only
   on multi-node clusters, every 600 s) re-fetches chunk fragments a
   node is missing from its peers.
3. Committed metadata is on a majority of voters.

Monitor with `kiseki-admin shards` (leaders) and
`kiseki-storage --endpoint http://<node>:9100 repairs list`.

To replace the node, drain it first: see
[Cluster Management](cluster-management.md#removing-a-node).

### Multiple node failure, quorum held

Raft continues with the surviving majority. Bring replacement nodes up
with the same `KISEKI_RAFT_PEERS` list. Note that learner catch-up
before promotion (I-SF3) is **not enforced** — see
[Cluster Management](cluster-management.md#adding-a-node).

### Multiple node failure, quorum lost

Raft cannot make progress. Recovery means forcing a new voter set from
the surviving node(s) with the most recent committed state. **No
shipped tool does this** — there is no `kiseki-admin` or
`kiseki-storage` verb for forced reconfiguration. Deltas committed on
the lost majority but not replicated to the survivors are lost.

### Tenant KMS loss

**Unrecoverable** by design (I-K11). If a tenant loses
[its own key](key-management.md#external-kms-providers-adr-028) and has no backup of it, data encrypted under those keys is
permanently unreadable. Kiseki provides no system-side escrow.

---

## Specified, not built

The following is the ADR-016 design. None of it ships; it is kept here
so the gap is visible.

- **Federation as primary DR**: async replication of ciphertext chunks,
  committed log deltas, control-plane config and per-tenant audit shards
  to a secondary site; RPO bounded by replication lag; failover by
  redirecting clients, with the tenant KMS reachable from both sites.
- **Snapshot contents**: per-shard Raft log snapshots, the
  `chunks/meta/` extent index, inline content (`small/objects/` or its
  resolved tier path), control-plane state (tenants, namespaces, quotas,
  compliance tags, federation peers) and key-epoch metadata (never key
  material). Chunk ciphertext referenced by extent, not copied.
- **Retention policy**: a maximum snapshot count and a scheduled
  (e.g. daily) backup, enforced by a task on the Raft leader with
  deletions recorded in the cluster audit log.
- **Full-site restore**: deploy a new cluster, restore a snapshot,
  generate new system master keys, re-point tenant KMS and re-wrap
  envelopes.

---

## Limitations (shipped)

- Snapshots contain no shard data today.
- No point-in-time restore, and restore does not apply anything.
- No cross-site replication.
- Backup never includes key material; system master keys and tenant
  KEKs are the responsibility of their key managers.
- The audit log is in memory and lost on restart (#4 in the escalation
  above), so backup and restore actions leave no durable audit trail.

The durability guarantees Kiseki is designed to meet are stated in
[the theorem](../architecture/theorem.md); this page describes how far
the shipped backup surface is from them.
