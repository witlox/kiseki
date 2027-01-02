# Troubleshooting

Look for what you see, and do what stands beside it. Where a command has `--control`, it also needs `--ca`, `--cert` and `--key`, or their [variables](../reference/settings.md#kiseki-admin).

## Where to look

```bash
journalctl -u kiseki-server -b | grep -E ' (ERROR|WARN) '   # the node's log, on the node
curl http://node1.example.com:9090/health                   # OK, or 503: no key yet
kiseki-admin status                                         # the whole cluster
kiseki-admin nodes
kiseki-admin shards                                         # does every shard have a leader?
kiseki-admin config show --all                              # what the nodes are set to
```

The last four need `KISEKI_ENDPOINT` and `KISEKI_ADMIN_TOKEN`. They answer

| | |
|---|---|
| 401 | `KISEKI_ADMIN_TOKEN` is not set where you run the command |
| 403 | it is not the one that the server has |
| 503 | the server has none |

## A storage node does not start

The program says why, in one line with `refusing to start` or the name of a variable, and ends.

| It is about | Why | What to do |
|---|---|---|
| a variable | It is malformed, or not allowed in production. | [Settings](../reference/settings.md), and [what production refuses](../reference/settings.md#what-the-production-profile-refuses) |
| TLS | One of the three variables for certificates is missing. | All three are needed in production. |
| the certificate and the voter | The URI in the certificate is not `spiffe://cluster/fabric/<host>` with the name of this node in `KISEKI_RAFT_PEERS`, or the node is listed by its IP address. | [What is in each certificate](../install/certificates.md#what-is-in-each-certificate) |
| the CRL | `KISEKI_CRL_PATH` names a file that cannot be read. | Put it there. |
| locking memory | The right is missing. | `LimitMEMLOCK=infinity` in the unit |
| the profile | The cluster was started with another `KISEKI_PROFILE`. | Set the one it was started with. Data of a `dev` cluster is not for production. |
| `(I-CP-Move)` | Metadata or small files would go to another place than before. | [Disks](disks.md#a-node-does-not-start-because-a-place-has-changed). Do not delete anything. |
| a port | Another program has it. | `ss -tlnp` |

**It starts, and is alone.** `KISEKI_NODE_ID` or `KISEKI_RAFT_PEERS` is missing. `kiseki-admin config show` has what it took.

**`/health` stays at 503.** It gets no key from the keyservers: see below.

## The keyservers

| What you see | Why |
|---|---|
| `/health` is 503 on all nodes | Most keyservers are down, or cannot be reached at port 9400 |
| ... on one node | Its certificate, its `KISEKI_KEYSERVER_ADDRS`, or the way from there to port 9400 |
| A keyserver does not start | [What can go wrong](../install/keyservers.md#what-can-go-wrong), and [its slots](../secure/keys.md#when-a-keyserver-does-not-start-because-of-its-slots) |
| `kiseki-admin keys status` shows another epoch on one node | It follows within 30 seconds (`KISEKI_MASTER_KEY_POLL_SECS`). If not, it does not reach a keyserver |

Never empty the data directory of a keyserver to make it start. **If most keyservers lose theirs, all data in the cluster is lost.**

## A shard has no leader

`kiseki-admin shards` shows it, and its buckets answer 503, or hang.

1. Are most of its voters up? With three, two are needed. Start those that are down. If they are lost: [when nodes are lost](backup.md#when-nodes-are-lost).
2. Do the nodes reach each other at port 9300, in both directions?
3. Are the certificates of all nodes valid? `openssl x509 -in node.pem -noout -dates`
4. Is the disk of a node's logs very slow, or full?

## Requests fail

| What the client gets | Why | What to do |
|---|---|---|
| TLS error, connection closed | Another CA, a certificate that has ended or is revoked, or a server name that is not in the node's certificate | `openssl s_client -connect node1.example.com:9100 -CAfile ca.pem -cert client.pem -key client.key` |
| S3 403 | The `<Code>` says which: no such key, a wrong signature, no right, or a clock more than 15 minutes off | [Signing in over S3](../clients/s3.md#authentication), [Rights](../secure/identities-and-rights.md) |
| `Permission denied` although the certificate is right | The bucket has no list. Without one it is open to nobody | [First tenant](../install/first-tenant.md#3-say-who-may-make-buckets-and-who-may-use-them) |
| A command of `kiseki-admin` is refused | The certificate has not the right role. An administrator of the cluster needs `OU=admin`, one of a tenant `OU=tenant-admin` | [Certificates](../install/certificates.md#what-is-in-each-certificate) |
| S3 507 | No space, or with the code `QuotaExceeded` a [quota](maintenance-and-limits.md#quotas) | below |
| S3 503 `SlowDown` | The tenant asks for more in a second than its quota allows | Ask later. Most clients do so by themselves |
| S3 503, otherwise | No leader, maintenance, or the node has not reached the control plane for a minute | `kiseki-admin shards`, `kiseki-admin maintenance show` |
| `EXDEV` on rename | The two names are in different shards | `mv` copies by itself. Use a [bucket with one shard](shards.md#what-a-bucket-with-several-shards-cannot-do) as a file system |
| `EFBIG` while writing | The file does not fit into what the node keeps before it is stored | [Memory](../reference/settings.md#memory-for-unstored-writes) |
| NFS `Stale file handle` | The file was deleted or replaced | Open it again |
| NFS or a mount does not connect | Firewall: 2049 and 2052, 9103 | [Network](../install/planning.md#network) |

**After a certificate was revoked** it goes on working until the servers have been [started again](../install/certificates.md#revoke-a-certificate) with the new list.

## Clocks

`kiseki_clock_skew_seconds` says how far the nodes are apart.

| Apart by | What happens |
|---|---|
| 0.5 s | A warning in the log |
| 5 s | The slower node answers 503 to a client that wants to see a write that it made at the faster one |
| 20 s | The slower node refuses writes that come through the faster one |

Repair the time service of the node that has `kiseki_clock_unsync` = 1.

## There is no space

```bash
kiseki-admin capacity
kiseki-admin pool list --control node1.example.com:9100      # each node has its own disks
df -h                                                       # on the node: all mounts
```

**Data disks:** [when disks are full](disks.md#when-disks-are-full).

**Data directory, or the mounts for metadata and small files:** delete what you no longer need, or [move a store to a larger disk](disks.md#move-metadata-or-small-files-to-another-disk). Do not delete files there by hand. To see what takes the space:

```bash
sudo du -sh /var/lib/kiseki/*
sudo cat /var/lib/kiseki/kiseki-tier-paths.json      # the stores that are elsewhere
```

### Space does not come back after a delete

It takes time, and some things stop it.

| What was deleted | When it goes |
|---|---|
| Large objects | after 5 minutes (`KISEKI_CHUNK_RECLAIM_GRACE_S`) |
| The old version of what was overwritten | counts as deleted after another 5 minutes (`KISEKI_REPLACED_KEEP_S`) |
| Small files | within one to two hours |
| Parts of failed writes | after a day; an upload that nobody ends after 7 days without a new part |

It stays as long as

- a [retention hold](../secure/retention-and-shred.md#retention-holds) covers it, or [HIPAA](../secure/retention-and-shred.md#what-hipaa-keeps) applies: 6 years;
- a [read pin](../reference/cli.md#read-pins) from before is there, 5 minutes at most;
- a shard has no leader, or most of its voters do not answer;
- a node cannot get [a tenant's own key](../secure/tenants-own-key.md#when-the-provider-does-not-answer) (`kiseki_own_key_failing_seconds`): then no small files are freed, of any tenant.

`kiseki_replaced_objects_waiting` says how many objects still wait. A cluster of one node does not free the parts of failed writes.

## A disk does not get empty

`kiseki-admin device show <id>` on the node that has the disk says what holds it up: [Take a disk out](disks.md#take-a-disk-out).

| What it says | What to do |
|---|---|
| `rebalance_rate_mb_s is 0` | [Set it](tuning.md#what-can-be-changed-while-a-node-runs), or cancel and begin again with `--throughput` |
| `which chunks are in use cannot be told` | A shard has no leader, or this node is behind. It goes on by itself |
| `the audit log does not take that the device is empty` | Most nodes of the audit log are away. It goes on by itself |
| `lost` above 0 | No node that answers has these pieces. Bring back the nodes that are down. If none is, **this data is lost**, and the disk is not given up |

## A shard grows and is not split

`kiseki_shards_not_split{reason}` says why: [splits](shards.md#splits-that-begin-by-themselves).

## The audit log

Records of operations wait on the node, in `audit-spool` in the data directory, until the audit log takes them. **Do not delete that directory**: what is in it is nowhere else.

| What you see | Why | What to do |
|---|---|---|
| `kiseki_audit_records_taken_timestamp_seconds` is more than a minute old | The node does not reach the audit log | Most nodes have to be up, and reach each other |
| `kiseki_audit_operations_refused_total` rises | A tenant has `operation-records first on`, and the audit log is away | As above |
| `kiseki_audit_records_no_room` is 1 | The records take as much as they may. **New operations leave none** | Lift holds, see that receivers run, add disks. A lower limit counts for new records only |
| `kiseki_audit_records_tenants_without_room` above 0 | The same, for some tenants | `kiseki-admin operation-records pipeline waiting` |
| `no old audit record is removed` in the log | Half of the nodes or more have handed nothing over for ten minutes | Bring them back, or [evict](nodes.md#take-a-node-out) those that were replaced |
| `no audit event grows old` in the log | The same for two days, or clocks differ | As above. Nothing is lost |

## Look for damage

In a cluster of several nodes missing and damaged copies are looked for every 10 minutes, and made again. To have one node look now:

```bash
kiseki-admin scrub --control node1.example.com:9100
kiseki-admin repairs --control node1.example.com:9100
```
