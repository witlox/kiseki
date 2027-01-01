# Troubleshooting

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

This guide covers common issues, diagnostic tools, and resolution
procedures for Kiseki clusters. Commands use the two shipped operator
CLIs: `kiseki-admin` (HTTP, metrics port `:9090`) and `kiseki-storage`
(gRPC `StorageAdminService`, served on the data port — always pass
`--endpoint http://<node>:9100`). The `kiseki-server` binary's own
subcommands are placeholders; where an earlier version of this page
used one, the shipped equivalent is given, or the absence of one is
stated.

`kiseki-admin` sends the token in its own `KISEKI_ADMIN_TOKEN`. HTTP 401
means that the variable is not set where you run it, 403 that the token is
not the server's, and 503 that the server has none configured (see
[Cluster Management](../admin/cluster-management.md)).

---

## Diagnostic tools

### Health endpoint

```bash
# "OK" (200) once the node holds its system master key from the
# keyserver group; 503 "NOT READY" until then (GH #109: the node refuses
# all data without it). It does not check Raft or storage.
curl http://node1:9090/health
```

### Event log

The event log holds categorized diagnostic events in memory (lost on
restart). Today only two producers write to it: `admin` events from the
backup/scrub buttons, and a `node` warning "N of M nodes
unreachable". Queries for other categories (`device`, `raft`,
`security`, …) are accepted and return nothing. See
[Monitoring](../admin/monitoring.md#event-store).

```bash
# All events from the last 3 hours
kiseki-admin events
curl http://node1:9090/ui/api/events

# Warnings from the last 24 hours (e.g. unreachable peers)
kiseki-admin events --severity warning --hours 24
curl 'http://node1:9090/ui/api/events?severity=warning&hours=24'
```

### Node status

```bash
kiseki-admin status                        # cluster summary
kiseki-admin nodes                         # per-node metrics and health
kiseki-admin shards                        # per-shard leader map
kiseki-storage --endpoint http://node1:9100 cluster status
```

### Logs

The server logs human-readable text to stdout (there is no JSON log
format). Under systemd every line lands at journald's default priority,
so filter on the level text rather than `--priority`:

```bash
# Errors and warnings
journalctl -u kiseki-server -f | grep -E ' (ERROR|WARN) '

# Raft-related lines
journalctl -u kiseki-server | grep -i raft
```

---

## Common issues

### Connection refused on data-path port (9100)

**Symptoms**: Clients cannot connect. `curl http://node:9090/health`
returns OK but gRPC connections to port 9100 fail.

**Diagnosis**:

1. Verify the port is listening:
   ```bash
   ss -tlnp | grep 9100
   ```
2. Check firewall rules:
   ```bash
   iptables -L -n | grep 9100
   ```
3. Check the server logs for bind errors:
   ```bash
   journalctl -u kiseki-server | grep "bind\|listen\|9100"
   ```

**Common causes**:

- Port conflict: Another process is using port 9100.
- Bind address: `KISEKI_DATA_ADDR` is set to `127.0.0.1:9100` instead
  of `0.0.0.0:9100`.
- Firewall: Port 9100 is not open between nodes or to clients.

### mTLS authentication failures

**Symptoms**: `AuthenticationFailed` errors in logs. Clients receive
gRPC `UNAUTHENTICATED` (16) status.

**Diagnosis**:

```bash
# Verify certificate validity
openssl x509 -in /etc/kiseki/tls/server.crt -noout -dates -subject -issuer

# Verify certificate chain
openssl verify -CAfile /etc/kiseki/tls/ca.crt /etc/kiseki/tls/server.crt

# Test TLS handshake
openssl s_client -connect node1:9100 \
  -cert /etc/kiseki/tls/client.crt \
  -key /etc/kiseki/tls/client.key \
  -CAfile /etc/kiseki/tls/ca.crt
```

**Common causes**:

- Certificate expired: Renew the certificate.
- CA mismatch: Client and server certificates signed by different CAs.
- Missing SAN: Server certificate does not include the hostname or IP
  the client is connecting to.
- Wrong OU: Tenant certificate has wrong OU, or admin certificate does
  not have `kiseki-admin` OU.

> **Warning — revocation covers only some listeners.** With
> `KISEKI_CRL_PATH` set, the storage node's TLS listeners (S3, NFS,
> pNFS DS, fabric TCP-framed, data-path gRPC, advisory gRPC) refuse a
> certificate the CRL revokes, and a node whose CRL cannot be read does
> not start. The Raft listener requires mTLS with a storage-node
> certificate and applies the CRL. The advisory TCP stream does too. The
> keyserver's gRPC listener does not check the CRL. The
> CRL is read once at start-up: a changed CRL takes effect on restart.
> Do not rely on revocation alone to cut off a compromised client; rotate
> the Cluster CA. Tracked as GH #339.

### Capacity full (ENOSPC)

**Symptoms**: Write operations return `PoolFull` errors. S3 PutObject
returns HTTP 507. NFS writes return EIO or ENOSPC.

**Diagnosis**:

```bash
# Device pool and per-device fill (these metrics are populated;
# kiseki_pool_capacity_* are not)
curl -s http://node1:9090/metrics | grep -E 'kiseki_storage_device_(used|total)_bytes|kiseki_pool_device_capacity_bytes'
kiseki-admin capacity
kiseki-storage --endpoint http://node1:9100 pools status <pool>

# Check system disk usage
df -h /var/lib/kiseki
```

**Resolution**:

1. **Add a device**: add its path to `KISEKI_RAW_DEVICES` and restart the node.
2. **Rebalance** — not available: `pools rebalance` records an id and
   moves no data (no rebalance worker ships).
3. **Add a node**: new data goes to it too.
4. **Delete data**: Remove compositions/objects to free space. Chunk GC
   runs every `KISEKI_CHUNK_GC_INTERVAL_S` seconds (default 60) and frees
   a chunk `KISEKI_CHUNK_RECLAIM_GRACE_S` seconds (default 300) after its
   last reference is gone, or after a write last asked for it. It frees nothing while a shard has no leader,
   or while most of a shard's voters do not answer.
   A chunk under a retention hold stays (I-C2b), and so does for six years what was deleted or replaced
   where [HIPAA applies](../admin/key-management.md#what-hipaa-keeps).
   An object that was overwritten counts as deleted `KISEKI_REPLACED_KEEP_S` seconds later (default 300).
   `kiseki_replaced_objects_waiting` says how many still wait, on the leader of their shard, and
   `kiseki_replaced_objects_removed_total` how many a node has removed.
   The bytes of small objects leave a node's `small` store within one to two hours (`KISEKI_SMALL_GC_INTERVAL_S`,
   default 3600), with the same grace period and the same conditions, and not before read pins from the time of the delete have ended.
   `kiseki_small_objects_freed_total` counts them.
   Chunks of writes that failed and of uploads that were given up leave after a day (`KISEKI_ORPHAN_TTL_S`, default 86400, the same on
   every node; a restart begins the day anew). An upload that its client does not abort is given up after 7 days without a new part
   (`KISEKI_UPLOAD_IDLE_S`, default 604800). `kiseki_orphan_chunks_freed_total` counts them. A server alone does not free them.
5. **Adjust thresholds** if the defaults are too conservative for your
   deployment:
   ```bash
   kiseki-storage --endpoint http://node1:9100 pools set-thresholds fast-nvme \
     --warn 80 --critical 90
   ```
   Whether the write path applies the percentage thresholds was not
   verified for this page; the always-applied check is "pool has fewer
   free bytes than the write".

### Metadata disk full (system partition)

**Symptoms**: Alert: "system disk metadata usage exceeds hard limit."
Raft may stall if the system disk is completely full.

**Diagnosis**:

```bash
# Check system partition usage
df -h /var/lib/kiseki
kiseki-admin metadata-capacity

# Check individual store sizes. Each store is a fjall database —
# a directory, not a file (ADR-022 rev-7), so `du -sh` sums the tree.
du -sh /var/lib/kiseki/raft          # all per-shard log databases
du -sh /var/lib/kiseki/chunks/meta
du -sh /var/lib/kiseki/small/objects
du -sh /var/lib/kiseki/metadata      # compositions + views

# Stores the ADR-049 resolver moved outside the data dir
cat /var/lib/kiseki/kiseki-tier-paths.json
```

The Raft log is one fjall database **per shard**
(`raft/log/shard-<uuid>/` single-node, `raft/shard-<uuid>/` clustered,
plus `raft/cluster_control/`), so size it per shard with
`du -sh /var/lib/kiseki/raft/*/` when one shard is the suspect.

**Resolution**:

1. From the soft limit on, small files over 128 bytes are not stored
   inline any more (I-SF2), so what still grows is something else.
2. There is no operator command to trigger Raft log compaction (the
   `kiseki-server compact` form shown in earlier versions of this page
   does not exist).
3. Delete data you no longer need; chunk GC (default every 60 s)
   reclaims unreferenced chunks.
4. A shard moves to another node only when its node is drained (see
   [Cluster Management](../admin/cluster-management.md#removing-a-node)).
5. If the system partition is persistently undersized, upgrade to
   larger NVMe for the system RAID-1.

---

## Raft diagnostics

### Leader election issues

**Symptoms**: `ShardUnavailable` errors. Writes fail intermittently.

**Diagnosis**:

```bash
# Per-shard leaders
kiseki-admin shards
kiseki-storage --endpoint http://node1:9100 shards get <shard-id>

# Raft lines in the log
journalctl -u kiseki-server | grep -i -E 'election|leader|vote'
```

`kiseki_raft_entries_total` and `kiseki_raft_commit_latency_seconds`
are registered but not populated, so `/metrics` cannot show election
or commit behaviour.

**Common causes**:

- **Network partition**: Raft peers cannot communicate. Check
  connectivity on port 9300 between all nodes.
- **Clock skew**: Large clock differences can affect election timing.
  The nodes compare their clocks every 10 s: see `kiseki_clock_skew_seconds`
  and `kiseki_clock_unsync` in [Monitoring](../admin/monitoring.md). The clock
  quality that a node reports with its timestamps is still a constant
  ([`2026-12-13-i-t6-clock-quality-is-asserted-never-measured.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-i-t6-clock-quality-is-asserted-never-measured.md)).
- **Disk latency**: HDD system disks cause 5-10ms fsync latency per
  Raft commit. Use NVMe or SSD for the system partition.

### Quorum loss

**Symptoms**: All writes fail. Reads may succeed (depending on
consistency model).

**Diagnosis**:

```bash
# Check how many nodes are reachable
for node in node1 node2 node3; do
  echo -n "$node: "
  curl -fs http://$node:9090/health >/dev/null && echo "OK" || echo "DOWN"
done
```

**Resolution**:

- If one node is down (3-node cluster): The remaining 2 nodes form a
  majority. Raft continues. Repair or replace the failed node.
- If two nodes are down: Quorum is lost, and no shipped tool forces a
  new voter set. See
  [Backup & Recovery](../admin/backup-recovery.md#multiple-node-failure-quorum-lost).

### Shard grows without splitting

**Symptoms**: A shard keeps growing; no split happens.

**Cause**: a large shard is split by itself (I-L6), unless something is against it.
`kiseki_shards_not_split{reason}` on the leader of the control plane says what, and its log
names the shard. Often the bucket is used as a file system, or the disk of a node is nearly full
([all reasons](../admin/cluster-management.md#splits-that-begin-by-themselves)). `kiseki-admin shards by-itself show`
tells whether it is on, and the limits.

**Resolution**: remove the reason, or split it by hand, which is possible while clients use it. A namespace
that will grow is better given more shards when it is created. On a single node
a shard with data is refused with `FAILED_PRECONDITION` (issue #223).

```bash
kiseki-admin shard split <shard-id> [--pivot <64-hex-char key>]
# or
kiseki-storage --endpoint http://node1:9100 shards split <shard-id>
```

If the split RPC fails, check that the shard has a leader
(`kiseki-admin shards`) — the handler forwards to it. `ABORTED` says that the
split was given up, because too few of the shard's voters answered or the new
shard got no leader; nothing has changed, so try again.

---

## Device issues

### Integrity scrub

```bash
# Cross-node scrub (multi-node clusters only; single-node returns
# FailedPrecondition "no fabric peers to scrub against")
kiseki-storage --endpoint http://node1:9100 scrub [--pool <name>]

# Progress / results
kiseki-storage --endpoint http://node1:9100 repairs list
```

What runs on its own: the cross-node scrub scheduler every 600 s on
multi-node clusters, and a device bitmap-vs-chunk-metadata consistency
check every 60 s when the persistent chunk store is active. The
`scrub_interval_h` tuning parameter is stored but not consumed.

`kiseki-admin scrub`, `POST /ui/api/ops/scrub` and the dashboard Scrub
button only log an event; they start nothing.

### SMART warnings

```bash
kiseki-storage --endpoint http://node1:9100 device-health [--device <id>]
kiseki-storage --endpoint http://node1:9100 devices get <device-id>
```

I-D3 specifies automatic evacuation when an SSD reports SMART wear
> 90 % or an HDD reports > 100 bad sectors. **Not wired**: the
predicate exists but has no caller. Act on SMART warnings yourself.

### Device evacuation

How to empty a disk and take it out is in
[cluster management](../admin/cluster-management.md#devices-and-evacuation). If an evacuation does not
get on, `kiseki-admin device show <id>` on the node that has the device says why:

| What it says | What to do |
|---|---|
| `rebalance_rate_mb_s is 0` | Set it, or cancel and begin again with `--throughput` |
| `which chunks are in use cannot be told` | A shard has no leader, or this node cannot catch up with it. It goes on by itself when that is over |
| `the audit log does not take that the device is empty` | The audit group has no majority. It goes on by itself |
| `waits_for_repair` above 0 | Other nodes have to answer first. See the node's log and `repairs list` |
| `lost` above 0 | No node that answers has these chunks. Bring back the nodes that are down. If there are none, the data is lost, and the device is not given up. A part of an upload that is not complete counts too, if too few other nodes have it |
| `held` above 0 | Nothing uses these chunks, but a retention hold covers them. They go when it is released |
| `not_asked_for` above 0 | No object uses these chunks. They were deleted just now, or are of an upload. They go by themselves after a day, if other nodes have the chunk too and no retention hold is on. A restart of the node begins the day again |

A device is `healthy`, `evacuating` or `removed`. `failed` is shown for one that is not there.

---

## Key management issues

### Key manager errors

A node fetches the system master key from the keyservers
(`KISEKI_KEYSERVER_ADDRS`) at boot and follows their epochs afterwards.
While no keyserver answers it refuses all data, and goes on asking. Errors about the node identity or a key store
under `$KISEKI_DATA_DIR/keys/epochs/` are about a store of the node's own,
which seals no data:

```bash
journalctl -u kiseki-server | grep -E 'key store|key manager|node identity'
kiseki-admin --endpoint http://node1:9090 keys status
```

`keys status` shows the system key epochs that the node got from the
keyserver; a node that holds none refuses all data. There is no `kiseki-server
keymanager …` subcommand and no `kms_reachability` metric. For the
keyservers see
[Key Management](../admin/key-management.md#system-key-manager).

### Tenant KMS unreachable

This is about a tenant with
[a key of its own](../admin/key-management.md#external-kms-providers-adr-028).
Its requests fail and can be tried again, other tenants are served, and
`kiseki_own_key_failing_seconds` rises.

1. `kiseki-admin own-key show`, as the tenant's admin: each node says what is in
   force and how its last question ended.
2. `the provider refused`: the role, the policy or the key at the provider. Vault
   says the same for a wrong name and a missing right, and its audit log tells them
   apart. The node's own log has the number of the answer.
3. `no answer`: the network, or the provider's certificate does not fit the
   authority that the tenant gave.
4. After five failures in a row a node leaves the provider alone for 30 s and then
   asks once. When that is answered it serves the tenant again.
5. If the tenant destroyed its key for good, shred it in Kiseki too, or cleaning up
   stands still for everybody.

### Crypto-shred verification

A shred by the keyserver (`kiseki-admin keys shred` or `keys break-glass`)
leaves a `requested` record and its outcome in the tenant's audit trail.
Records from builds before 2026-12-19 may name a shred that destroyed
nothing. List them:

```bash
kiseki-admin audit query --type key-destruction --limit 5
```

`kiseki_crypto_shred_total` stays at 0 and no `security` events are
produced.

### Records of operations do not get to the audit log

Each node hands the records of what was done with data over to the audit log every ten seconds. Alert if
`time() - kiseki_audit_records_taken_timestamp_seconds` of a node is more than a minute: the node cannot reach the audit
group, or cannot store the segments. The records stay in `audit-spool` below `KISEKI_DATA_DIR` until it can, as long as there is room
(see below). Do not delete that directory: what is in it is nowhere else. A file there that ends in `.aside` was not handed over (the data
directory was put back from a copy, or the file could not be read), and does not count for the metric. The metric is 0 at a server
without `KISEKI_DATA_DIR`, which keeps no records.

`kiseki_audit_operations_refused_total` counts operations of tenants that have `operation-records first on`. They are refused with
503 (or `UNAVAILABLE`, or a delay over NFS) while the audit log cannot take their records.

If a node is lost for good, take it out of the cluster. A minute later the audit log says of it which time is missing.

### There is no room for records of operations

They take a tenth of a disk at most, whatever the limits are. Beyond that new operations leave no record, and those that are there stay.
Operations go on, and `kiseki-admin` tells the tenant's admin from when to when records are missing. Only a tenant with
`operation-records first on` is refused.

| Metric of a node | What it says |
|---|---|
| `kiseki_audit_records_device_permille` | What segments take of the data device that is fullest of them, in thousandths. At 90 on one device of any node all nodes stop, and go on below 85. Alert at 50. |
| `kiseki_audit_records_no_room` | 1 while no operation on this node leaves a record. Alert at once. |
| `kiseki_audit_records_tenants_without_room` | So many tenants leave none, because a hold, or a receiver that does not come, keeps too much of theirs, or because they have too much in the spool while the audit group is away. |
| `kiseki_audit_pipeline_oldest_timestamp_seconds` | When the oldest record ended that the receiver of some tenant has not confirmed, or when an event of it (a key, a login, what an admin did) had been in the audit log for up to a day; 0 if there is none. The leader of the audit log has it, so look at the highest of all nodes. Alert if it is days behind. `kiseki-admin operation-records pipeline waiting` says whose it is. |
| `kiseki_audit_events_marked_timestamp_seconds` | When the audit log last set the time by which its own events (keys, logins, admin actions, policies, workflows) grow old: about once a day. The leader of the audit log has it, so look at the highest of all nodes. Alert if it is more than two days ago. |
| `kiseki_audit_events_overdue_timestamp_seconds` | Since when the oldest of these events is past its time and stays all the same, for a hold or for a pipeline of a tenant; 0 if there is none. The leader's log says whose, and why. It is no fault, but they take memory at every voter of the audit log. |
| `kiseki_audit_spool_bytes`, `kiseki_audit_spool_max_bytes` | What waits on the system disk, and how much may. The second is a tenth of the disk, less what the audit group and, if the data is in files on the same filesystem, the segments take there. |

The log of the node and of the group's leader names the device. What helps at once is a larger device, or to lift a hold. A lower limit
(`kiseki-admin operation-records limits`) counts for new records, so it helps only later. A retention
hold on data does not keep the bytes of removed records.

"No old audit record is removed" in the leader's log: half of the nodes or more have handed nothing over for ten minutes, so the
log cannot tell how late it is. Nodes that were replaced count until they are evicted.

"No audit event grows old" in the leader's log: the same for two days, or the clock of the leader is more than a minute from what the nodes have
handed over. Check the clocks, and evict nodes that were replaced. Nothing is lost by it: events stay longer.

---

## Gateway issues

### S3 errors

Common S3 error codes returned by the gateway:

| Error | Cause | Resolution |
|-------|-------|------------|
| 403 Forbidden | Over TLS: no access key and no tenant certificate, an unknown or revoked key, a signature that does not match, or a clock that is more than 15 minutes off. The `<Code>` says which. | See [S3 API — Authentication](../guide/s3-api.md#authentication). |
| 404 Not Found | Bucket or object does not exist | Verify namespace and key. |
| 507 Insufficient Storage | Pool full | Add capacity. See Capacity Full above. |
| 503 Service Unavailable | Raft quorum lost, the cluster or the shard is in maintenance, or the node has not reached the control plane for a minute | `kiseki-admin maintenance show` says what is in maintenance. Otherwise wait for recovery. |

### NFS errors

| Error | Cause | Resolution |
|-------|-------|------------|
| ESTALE | Shard split caused file handle invalidation | Retry the operation. |
| EIO | Internal error (chunk read failure, key manager error) | Check server logs. |
| ENOSPC | Pool full | Add capacity. |
| EXDEV | Cross-shard rename (I-L8) | Use copy + delete instead. |
| ENOTSUP | Writable shared mmap (I-O8) | Use read/write instead of mmap for writes. |

NFS `COMMIT` / `fsync(2)` returning success does not mean the data is on
disk today — see
[Durability](durability.md#fsync2-semantics).
