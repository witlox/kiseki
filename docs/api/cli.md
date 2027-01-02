# CLI Reference

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki ships these binaries (plus the test-only `kiseki-profile`, and `kiseki-keyserver`, which like the server has no subcommands):

| Binary | Crate | Purpose |
|---|---|---|
| `kiseki-server` | `kiseki-server` | Storage node daemon. No subcommands — configuration is via environment variables (see [Environment Variables](environment.md)). |
| `kiseki-admin` | `kiseki-server` | The tool for administrators. What changes something goes over gRPC with the administrator's certificate; some reads go over HTTP. It is in the image of the server too: `docker exec <container> kiseki-admin …`. |
| `kiseki-client` | `kiseki-client` | Compute-node client: FUSE mount, staging bookkeeping, cache management, diagnostics. Documented at the end. |

---

## kiseki-server

```
kiseki-server
```

Starts the storage node. All configuration is via environment variables — there are no positional arguments or subcommands. With any word on its command line, `--help` and `--version` too, it starts nothing, says so and exits with 2. Run with `KISEKI_DATA_DIR=/var/lib/kiseki` (or unset for in-memory mode), `KISEKI_DATA_ADDR=0.0.0.0:9100` (the default), etc. Full list in [Environment Variables](environment.md).

---

## kiseki-admin

It reaches the nodes in two ways.

**Over gRPC, with a certificate.** Most commands, and all that change devices, pools, shards, keys or nodes. They take

| Option | Variable | |
|---|---|---|
| `--control HOST:PORT[,HOST:PORT...]` | `KISEKI_CONTROL` | The management addresses of the storage nodes (`KISEKI_MGMT_ADDR`), or their data addresses (`:9100`) where they have none |
| `--ca`, `--cert`, `--key` | `KISEKI_ADMIN_CA`, `KISEKI_ADMIN_CERT`, `KISEKI_ADMIN_KEY` | The cluster's authority, and your certificate and its key, as PEM files. The audit log has the name that is in the certificate |
| `--no-tls` | none | In place of the three, for a cluster without certificates. It has to be written out, and is refused when one of the three is written beside it; their variables are then not used. A node with TLS answers nobody so, but what was asked has gone over the network in clear |

Who is asked depends on the command:

| Commands | Who answers |
|---|---|
| `device`, `pool`, `tuning`, `scrub`, `repair-chunk`, `repairs`, `shard list`, `shard show` | The one node after `--control`. Each node has its own devices, pools, tuning and repairs, and a change at one is not made at the others. With several addresses the command is refused. The answer ends with the node that gave it (`answered_by` in JSON) |
| `shards by-itself`, `limits`, `merges`, `keep`, `bounds` | The node that leads the control plane |
| `shard split` | Any node that has the shard: those after `--control` are asked in turn |
| `shard merge` | Any node |
| `drain`, `drain cancel`, `maintenance` | The node that leads the control plane. Name all nodes; the command finds it |

**Over HTTP, with a token.** `status`, `nodes`, `capacity`, `metadata-capacity`, `events`, `history`, `shards`, `forwarding`, `drain status`, `keys status`, `audit query`, `config show`, `tenant` and `topology`. They go to one node's metrics port in plain HTTP.

Default endpoint: `KISEKI_ENDPOINT` env var, or `http://localhost:9090`.

The server's admin tier requires `Authorization: Bearer <KISEKI_ADMIN_TOKEN>` by default (see [REST API](rest.md#authentication-tiers)), and `kiseki-admin` sends the token that it finds in its own `KISEKI_ADMIN_TOKEN`. There is no option for it, as other users of the machine can see a command's options. A wrong token gets 403, none 401, and a server without a token configured answers 503. The connection is plain HTTP, so the token can be read on the way: use a trusted network or a tunnel.

`kiseki-admin help` prints the authoritative command list.

### status

```
kiseki-admin --endpoint http://storage-node:9090 status
```

Cluster status summary: node count, Raft entries, gateway requests, data written/read, and active connections. It warns of every node whose metadata or small files are on the disk of the system.

```
Cluster Status
══════════════
Nodes:       3/3 healthy
Raft:        42,567 entries
Requests:    1,234 served
Written:     12.5 GB
Read:        8.2 GB
Connections: 15 active
```

### nodes

```
kiseki-admin nodes
```

Per-node table with health badges + per-node metrics aggregated across the cluster.

### events

```
kiseki-admin events [--severity {info|warning|error|critical}] [--hours N]
```

Filtered event log. `--hours` defaults to 3.

### history

```
kiseki-admin history [--hours N]
```

Metric history time series (default 3 h).

### maintenance

```
kiseki-admin maintenance on|off [--shard ID] --control HOST:PORT,… --ca CA --cert CERT --key KEY
kiseki-admin maintenance show --control HOST:PORT,… --ca CA --cert CERT --key KEY
```

The cluster, or one shard, takes no new writes until it is turned off (I-O6). `on` waits for up to 150 seconds until every node has stored
what it took before, says what is left, and ends with an error if the setting is not in force at every node by then. `on` and `off` take a cluster admin's certificate, `show` also one of the on-call roles. See
[Cluster Management](../admin/cluster-management.md#maintenance-mode).

### backup, snapshot

There is no backup of a cluster's data yet. Both words end with an error that says so, and nothing is done. What protects
data, and how to copy it out, is in [Backup & Recovery](../admin/backup-recovery.md).

### shards / forwarding

```
kiseki-admin shards                       # ADR-008 rev 2 per-shard leader map
kiseki-admin forwarding                   # stale-leader counters
kiseki-admin shards by-itself show|on|off
kiseki-admin shards limits [objects=<number>] [bytes=<size>] [writes=<size>] [floor-from=<number>]
kiseki-admin shards merges [below=<percent>] [after=<hours>]
kiseki-admin shards keep <bucket> show|on|<percent>|off
kiseki-admin shards bounds show
kiseki-admin shards bounds <tenant-id> show|off
kiseki-admin shards bounds <tenant-id> min=<number> max=<number>
kiseki-admin bucket make <name> shards=<number> [keep]
```

A cluster splits its shards by itself ([when, and what holds it back](../admin/cluster-management.md#splits-that-begin-by-themselves)), and
merges them ([when](../admin/cluster-management.md#merges-that-begin-by-themselves)). `by-itself`, `limits` and `merges` set that for the whole cluster. Only a cluster admin may do so; the on-call roles may `show` it.

- `by-itself off` stops both, and keeps [votes on the disks where they are](../admin/cluster-management.md#votes-that-leave-slow-disks). What has begun goes on, and `shard split` and `shard merge` work as before.
- `limits` says from when on a shard is split. What is not named stays as it is, and no limit can be less than a hundredth of its default.
  - `objects` (1000000): the objects, directories and kept versions of one shard. During a split the reads of the bucket stop on each
    node, for about 0.4 s with 100000 objects and 6 s with a million; above a second clients are told to try again. The command warns if you set more than a million, and refuses more than two million.
  - `bytes` (10 GiB): the bytes of the objects of one shard that are no larger than 64 KiB.
  - `writes` (8 MiB): the bytes a second that go through the log of one shard, averaged over 10 minutes. Large objects do not go through it.
  - `floor-from` (100000): a bucket with so many objects gets shards for the nodes: three for every two nodes, 64 at most.

- `merges` says when two neighbours are merged. What is not named stays as it is.
  - `below` (25, at most 50): both together have to be below so many per cent of each of the first three limits. 0: nothing is merged by itself.
  - `after` (24, 1 to 720): for so many hours without a break.
- `keep` is for the tenant's admin, for a bucket of the tenant. `on`: its shards are never merged by themselves, for example because it was made with many for a load that is still to come.
  A number (1 to 50): only below so many per cent; the lower of this and the cluster's counts. `off`: as the cluster does.

- `bucket make` is for the tenant's admin: a new bucket that begins with so many shards ([when that helps](../admin/cluster-management.md#a-bucket-that-begins-with-several-shards)). With `keep` its shards are
  never merged by themselves (`shards keep <name> on`).
- `bounds` says how many shards the admin of a tenant may ask for, from 1 to 64. Only a cluster admin sets it, and without it `bucket make` makes nothing. If `shards` is below `min`, the command makes nothing and says which
  number to ask for. `bounds show` is for the tenant's admin.

They take `--control`, `--ca`, `--cert` and `--key`, as `access-key` does. All nodes have to be upgraded before the first of them that changes something.

### topology (compliance tags and read staleness)

```
kiseki-admin topology namespace-create <namespace> --tenant <uuid> [--shards <1 to 64>] [--compliance hipaa]...
kiseki-admin topology namespace-set-read-staleness <namespace> <ms>|default
```

A namespace given by name is the S3 bucket of that name. One given as a UUID is the namespace with that id, not the bucket named so. Tags (`hipaa`, `gdpr`, `revfadp`) can only be given at creation. A namespace may prefer
how old an S3, object or native read may be: 2000 to 10000 ms, 5000 by default. A HIPAA tag on the namespace or its organization
holds every read to 2000 ms, whatever the namespace prefers (I-K9), keeps the tenant's audit events for 6 years at least (I-A8), and keeps what is deleted or replaced in the bucket [for 6 years](../admin/key-management.md#what-hipaa-keeps): the space does not come back before. Send both commands to the leader of the control plane; another node refuses them.

### audit query

```
kiseki-admin audit query [--tenant <uuid>] [--type key-rotation] [--limit 200] [--from 1]
```

Reads the responding node's replica of the replicated audit log (D29a). `--tenant` needs `KISEKI_AUDIT_CROSS_TENANT_READ=true` on the server: a tenant-scoped read from the admin surface is a documented downgrade per I-A3 and is logged in that tenant's audit shard. `--local-only` is also accepted. `--type` accepts any
`AuditEventType` variant in kebab- or PascalCase (`key-rotation`,
`KeyRotation`, `KEYROTATION`). Old events leave the log (`operation-records limits events`); the last line then says before when
(`removed_before_ms` in JSON), also if nothing is found.

### drain

```
kiseki-admin drain <node-id>              # take a node out for good
kiseki-admin drain cancel <node-id>
kiseki-admin drain status                 # list drains, over HTTP
kiseki-admin drain force <node-id> --reason TEXT   # a dead node, although others are missing too
kiseki-admin drain force status
kiseki-admin drain force approve <request> [--yes] # another cluster admin
kiseki-admin drain force refuse <request>
```

All but `drain status` take `--control`, `--ca`, `--cert` and `--key`. `drain` and `drain cancel` take a cluster admin's certificate.
`drain force` can lose acknowledged writes and takes two cluster admins with a
certificate each. See
[Forcing a dead node out](../admin/cluster-management.md#forcing-a-dead-node-out).

### device

```
kiseki-admin device list
kiseki-admin device show <device-id>
kiseki-admin device evacuate <device-id> [--throughput <mb/s>]
kiseki-admin device cancel <device-id>
kiseki-admin device remove <device-id>
```

These are the data devices of the one node after `--control`. See [Devices and evacuation](../admin/cluster-management.md#devices-and-evacuation). There is no command that adds one: a node gets its devices by `KISEKI_RAW_DEVICES` when it starts.

### pool

```
kiseki-admin pool list
kiseki-admin pool show <name>
kiseki-admin pool status <name>
kiseki-admin pool create <name> --durability replication|erasure_coding|inline
    [--replication-copies N] [--ec-data N --ec-parity N] [--role chunk|metadata|inline]
    [--device-class nvme|ssd|hdd|mixed] [--initial-capacity SIZE]
    [--inline-threshold SIZE] [--replication-ceiling SIZE] [--slab-ec]
kiseki-admin pool set-durability <name> --durability replication|erasure_coding|inline
    [--replication-copies N] [--ec-data N --ec-parity N]
```

`create` and `set-durability` validate per ADR-005: replication copies in `[2, 5]`, EC data shards `[2, 16]`, EC parity shards `[1, 8]`. `set-durability` is refused when the pool has data: the data that is there would have to be written again.

`status` calls a pool `warning` from 70 % full, `critical` from 85 % and `readonly` from 95 %. These are names: nothing acts on them, and they cannot be changed ([pool capacity thresholds](../admin/cluster-management.md#pool-capacity-thresholds)).

### tuning

```
kiseki-admin tuning show
kiseki-admin tuning set rebalance_rate_mb_s=<0..500>
```

`show` has the 8 parameters from ADR-025 §"Cluster-wide tuning", as the node that is asked has them. Only `rebalance_rate_mb_s` does something: an evacuation of a device keeps to it. The server refuses a change of another one (`UNIMPLEMENTED`) and changes nothing, because nothing reads them yet: `compaction_rate_mb_s`, `gc_interval_s`, `scrub_interval_h`, `max_concurrent_repairs`, `stream_proc_poll_ms`, `inline_threshold_bytes`, `raft_snapshot_interval`.

Persisted to `<KISEKI_DATA_DIR>/tuning/` (a fjall database; ADR-022 rev-7) when the data dir is set; in-memory otherwise. Survives server restart.

### shard

```
kiseki-admin shard list [--tenant <uuid>]
kiseki-admin shard show <shard-id>
kiseki-admin shard split <shard-id>
kiseki-admin shard merge <shard-id> <shard-id>
```

`list` and `show` say what one node has. `split` cuts the range of keys in the middle and answers with both shards: the old one keeps the lower half, the new one has the upper. `merge` takes two adjacent shards in either order: the upper one takes the keys of both, and the lower one stays listed with an empty range (ADR-034 §2a). For one shard that is to take no writes see [maintenance](#maintenance).

### scrub, repair-chunk, repairs

```
kiseki-admin scrub
kiseki-admin repair-chunk <chunk-id>
kiseki-admin repairs [--limit N]
```

`scrub` has one node look for lost copies now, in a cluster of several nodes. It answers at once with the number of the scrub, which goes on by itself. `repair-chunk` looks at one chunk, and says so if nothing was missing. `repairs` has the last N repairs of the node since it started (100, at most 1000), the newest first.

### What is recorded

Each call of `StorageAdminService` is a span `StorageAdminService.<RpcName>` and counts in `kiseki_storage_admin_calls_total{rpc, outcome}`, where `outcome` is one of `ok`, `client_error`, `server_error`, `unimplemented`. Each change is in the audit log with the name in the certificate. In a cluster without certificates the name is `unauthenticated (no TLS)`.

### keys

```
kiseki-admin keys status                  # the system key epochs the node holds
kiseki-admin keys rotate --reason TEXT    # a new epoch, on the keyserver
kiseki-admin keys retire <--up-to EPOCH | --cancel ID> --reason TEXT
                                          # seal again what older epochs sealed
kiseki-admin keys destroy --retirement ID --reason TEXT [--yes]
                                          # destroy those epochs; IRREVERSIBLE
kiseki-admin keys shred <tenant-id> [--yes] [--without-hold-check --reason TEXT]
                                          # the tenant's admin; IRREVERSIBLE
```

`keys rotate` asks the keyserver for a new system key epoch, over mTLS
with a cluster admin's certificate (`OU=admin`); see
[System key rotation](../admin/key-management.md#system-key-rotation). It
takes the same keyserver options as `keys shred` and `keys break-glass`,
below. It prints
the new epoch. If it fails with anything but "not the key group's leader",
"was not attempted" or a refusal, the key may have been rotated: look in
the audit log before you ask again, not at `keys status`, which follows
later.

`keys status` shows the epochs with which the node seals (the current one)
and opens data. After a rotation a node follows at its next check
(`KISEKI_MASTER_KEY_POLL_SECS`, 30 s by default).

`keys retire --up-to EPOCH` has the storage nodes seal again, under the current
epoch, the chunks that are sealed under `EPOCH` or an earlier one. It destroys
no key. The epoch must be older than the current one. It prints the retirement's
id, which `--cancel` takes. Same certificate and options as `keys rotate`; see
[Retiring old epochs](../admin/key-management.md#retiring-old-epochs).

`keys destroy --retirement ID` destroys the keys of these epochs on the
keyservers, once `keys status` says that the retirement is through. Every
storage node has to confirm it. It asks the operator to retype the id unless
`--yes`. Same certificate and options; see
[Destroying the old keys](../admin/key-management.md#destroying-the-old-keys).

`keys shred` destroys a tenant's keys on the keyserver, which makes all its
data unreadable. Only the tenant's own admin may (a certificate with the
tenant's SAN and `OU=tenant-admin`); a cluster admin uses `keys
break-glass`. It asks the operator to retype the tenant id unless `--yes`.
It is refused while data under a GDPR or revFADP tag is under no retention hold;
see [Key Management](../admin/key-management.md#crypto-shred).

```
kiseki-admin retention-hold set <hold-id> bucket <bucket>|tenant <tenant-id> --reason TEXT
kiseki-admin retention-hold release <hold-id>
kiseki-admin retention-hold list
```

`retention-hold` keeps data on the disks until the hold is released, whatever is
deleted, as a cluster admin and with the options of `access-key`. It takes a
bucket's name or the id of its namespace. `list` shows all there are, by ids. One that is set by `hipaa-tag` follows from
the tag of a tenant or a namespace, and cannot be released.

The break-glass RPCs are reachable through `keys break-glass`, which
talks to the keyserver over mTLS with the caller's own certificate:

```
kiseki-admin keys break-glass propose <tenant-id> --reason TEXT [--without-hold-check]   # cluster admin
kiseki-admin keys break-glass approve <request-id> [--without-hold-check]                # a second admin
kiseki-admin keys break-glass respond <request-id> --acknowledge|--object [--without-hold-check]   # the tenant admin
kiseki-admin keys break-glass execute <request-id> [--yes]        # IRREVERSIBLE
```

Each takes `--keyserver HOST:PORT[,HOST:PORT...] --ca PEM --cert PEM
--key PEM` (the keyservers are asked in turn for the one that leads), or
`KISEKI_KEYSERVER`, `KISEKI_ADMIN_CA`, `KISEKI_ADMIN_CERT` and
`KISEKI_ADMIN_KEY`. `execute` asks the operator to retype the request id
unless `--yes`. The keyserver decides who may call each step; the CLI
only carries the certificate. `respond` needs the tenant admin's
certificate: the tenant's canonical SAN plus `OU=tenant-admin`. A
workload certificate of the tenant is refused (D26a-ii).

### access-key

```
kiseki-admin access-key create              # prints the id and, once, the secret
kiseki-admin access-key list
kiseki-admin access-key revoke <access-key-id>
```

A tenant's S3 access keys
([ADR-058](../decisions/adr/058-s3-access-keys.md)). Over TLS S3 takes such a key
or a tenant's certificate. Only the tenant's own admin may use these commands
(a certificate with the tenant's SAN and `OU=tenant-admin`).

Each takes `--control HOST:PORT[,HOST:PORT...] --ca PEM --cert PEM --key PEM`,
or `KISEKI_CONTROL`, `KISEKI_ADMIN_CA`, `KISEKI_ADMIN_CERT` and
`KISEKI_ADMIN_KEY`. The addresses are the storage nodes' management addresses
(`KISEKI_MGMT_ADDR`), or their data ports (9100) where that is unset, so a
tenant's admin needs a way to that network;
the nodes are asked in turn for the one that leads the control plane. If
`create` fails with anything but "not the leader" or a refusal, look at `list`
before you ask again: a key may be there whose secret nobody has. Revoke it.

### own-key

For a tenant that keeps [a key of its own](../admin/key-management.md#external-kms-providers-adr-028)
in a HashiCorp Vault.

```
kiseki-admin own-key mark <tenant-id>
kiseki-admin own-key unmark <tenant-id>
kiseki-admin own-key use --address URL --vault-key NAME [--role NAME] [--mount PATH]
                         [--login PATH] [--namespace NAME] [--authority PEM-FILE] [--one-node]
kiseki-admin own-key show
kiseki-admin own-key drop <id>
```

| Command | Who | Asks |
|---|---|---|
| `mark` | a cluster admin or the tenant's admin | the keyservers |
| `unmark` | the tenant's admin, until a node has wrapped a share for the tenant | the keyservers |
| `use` | the tenant's admin | both |
| `show` | the tenant's admin | the nodes |
| `drop` | the tenant's admin | the keyservers |

- `--keyserver` and `--control` name the addresses, `--ca`, `--cert` and `--key` are
  for  both. Name all storage nodes after `--control` for `use`: two of them try the key,
  and the one that leads the control plane records it. In a cluster of one node say
  `--one-node`.
- `--role` is `kiseki`, `--mount` is `transit` and `--login` (where the `cert` method
  is mounted) is `cert` unless you say otherwise. `--authority` checks the provider's
  certificate; without it the public authorities do.
- The first `use` for a tenant waits about two minutes before it puts the key into
  force, and says so. If you stop it meanwhile, begin again.
- `use` either puts the key into force or changes nothing. If its last step is not
  answered, `show` says what is in force.
- `drop` forgets an earlier configuration, by the id that `show` prints. At most
  eight are kept.
- With `--json` `show` prints a row for each node.

### unnamed

```
kiseki-admin unnamed list <bucket>
kiseki-admin unnamed name <bucket> <object-id> <new-name>
kiseki-admin unnamed remove <bucket> <object-id>
```

Objects are reached by their names. An object that no name leads to is there, takes
up space, and nobody can read it: a version that was replaced by a later write, or an
object that the native API stored before it asked for a name. The list has
its id, when it was written, its size, and whether it was replaced.

- `name` stores the content under a name that nothing has yet, and removes the
  object without a name. For a version that was replaced, that brings it back.
  Such a version leaves by itself after `KISEKI_REPLACED_KEEP_S` (300 s by default); the others stay until they are removed.
It takes objects of up to 256 MiB. The new object gets the entries that the
  [bucket's list](#rights) has for `files`. If there are none, the command is refused, because nobody
  could read the object: set the bucket's rights first.
- `remove` destroys the object. It cannot be undone. Where HIPAA applies it destroys nothing: an object that never had
  a name counts as deleted from then on, and the answer says until when it stays.
- Where HIPAA applies, what was deleted is in the list too, and stays [for six years](../admin/key-management.md#what-hipaa-keeps) from then:
  a second `remove` is refused and says until when, and `name` leaves the old object where it is.

`<bucket>` is the bucket's name or the namespace's id. Only the tenant's own admin
may use these commands. Naming and removing are in the audit log, with the object's id
and without the name. They take the same options as `access-key`; any storage node
answers.

### identity-provider

```
kiseki-admin identity-provider list
kiseki-admin identity-provider set <issuer> --audience NAME [--keys <file>|--fetch-keys]
             [--groups-claim CLAIM] [--group-prefix TEXT] [--require CLAIM=VALUE]...
             [--subject-claim CLAIM] [--realm REALM [--realm-in-subject] [--ignores-case]]
             [--replaces CHANGE] [--bring-back] [--means-others]
kiseki-admin identity-provider sync <issuer>
kiseki-admin identity-provider keys <issuer> <file>
kiseki-admin identity-provider remove-key <issuer> <key id>
kiseki-admin identity-provider keytab <issuer> <file>
kiseki-admin identity-provider remove-service-key <issuer> nfs/<name> [--version N]
kiseki-admin identity-provider remove <issuer>
kiseki-admin identity-provider end-sessions <issuer>|--all
```

Whose tokens say who somebody of your tenant is
([ADR-059](../decisions/adr/059-identities-and-rights-inside-a-tenant.md)). For the tenant's
admin, with `--control`, `--ca`, `--cert` and `--key` as for `access-key`. The native
API and mounts take tokens, and an S3 client trades one for a short-lived key
([guide](../guide/s3-api.md#keys-for-a-person-or-a-job)). An NFS client shows a certificate that was
made from one ([guide](../guide/nfs-access.md#who-the-client-is)).

With an access key, and over NFS without such a certificate, only what a list gives `anyone` is allowed.

- `set` enters a provider, or replaces all that was said about it. The issuer is an `https`
  URL, written exactly as the provider's tokens have it. `--audience` is what their `aud`
  has to name: without it, a token that somebody gave to another service would work here.
- `--keys` is the provider's published key set (a JSON Web Key Set, at the `jwks_uri` of
  `<issuer>/.well-known/openid-configuration`); `-` is the standard input. The first `set`
  needs it. Later ones keep the keys that are there if it is left out. Only RS256 and ES256
  keys with an id are taken. At most 8 providers, each with at most 32 keys and 4 KiB (15
  RSA keys of 2048 bits).
- `--replaces` is needed if the provider is there already: it names the change that `list`
  shows in its first line, so that nobody writes over what another admin did. `set` says
  everything anew: a `--require` that you leave out is gone.
- `--require` names a claim and the value that it must have. Use it with a provider that
  serves everybody, for instance `--require hd=example.org`: otherwise `every` identity in
  a list means everybody who has an account there.
- `--groups-claim` is `groups` if it is left out. With `--group-prefix` only the groups that
  begin with it count. If no token has the claim that you name, nobody has groups, and
  what a list denies to a group is denied to nobody.
- `sync` takes what the provider publishes now. This machine fetches it, over HTTPS, so it has
  to reach the provider. `--fetch-keys` does the same for `set`. `keys` takes it from a file, for
  a machine that cannot. If the provider's certificate is not of a public authority, name yours
  in `KISEKI_IDP_FETCH_CA` (a PEM file). `HTTPS_PROXY` is honoured.
  Where the operator permits the provider's host
  ([`KISEKI_IDP_FETCH_HOSTS`](environment.md#identity-providers)), the cluster does this by
  itself, and an admin needs it for the first `set` only.
- What a key vouched for that is no longer published ends; everybody else stays logged in.
- `remove-key` is for a key that was stolen. It ends what the key vouched for, and `sync` or `keys`
  does not bring it back although the provider still publishes it, whatever its id, also
  after the provider was removed and entered again. `set --keys` refuses a set that has it;
  `--bring-back` takes it all the same. If it was the only key, nobody is let in by this
  provider until there is another. About 64 such keys are remembered for a tenant; after
  that `keys` is refused, and new ones are entered with `set --keys --bring-back`.
- `--subject-claim` names the claim that says who somebody is; `sub` if it is left out. The provider
  must never give the same value to somebody else later. Lists name people by it.
- `--realm` says that this provider and a Kerberos realm know the same people, so that a ticket of `alice` in the
  realm and a token whose claim is `alice` are one identity. With `--realm-in-subject` the claim is
  `alice@REALM`. `--ignores-case` is for a realm that gives tickets to `Alice` and `alice` alike: then only names in
  lower case count, in tickets and in tokens. **If the two do not know the same people, a ticket lets somebody
  in as somebody else.** A realm belongs to one provider of a tenant.
- Changing the claim, the realm or these two changes whom the names in your lists mean. `set` refuses that,
  also for a provider that was removed and is entered again, unless you say `--means-others`.
- `keytab` enters the keys of the services that people get tickets for: `nfs/<name>`, one for each name by which
  clients mount, and one for each data server of pNFS. Other keys in the file are left out, and the command
  names them. Only AES keys are taken. A new version comes beside the older ones, so tickets that
  people have go on working; take the old one away with `remove-service-key` once they are over. At most
  512 names, each with 8 keys. **Whoever has such a key can make tickets for everybody of the realm.** `list` shows names
  and versions, and never a key.
- `end-sessions`: nothing that was issued before now counts, nor in the next 5 s, since the
  provider's clock may be ahead. With `--all` that also goes for a provider that you enter
  later. Everybody has to get a new token then.

### rights

```
kiseki-admin rights show <bucket>
kiseki-admin rights set <bucket> <file>
kiseki-admin rights show --tenant
kiseki-admin rights set --tenant <file>
kiseki-admin rights policy show <bucket>
kiseki-admin rights policy set <bucket> <file>
kiseki-admin rights policy remove <bucket>
```

Who may do what inside a tenant
([ADR-059](../decisions/adr/059-identities-and-rights-inside-a-tenant.md)). Every
operation asks for these rights, over S3, NFS, a mount and the native API.

**A bucket without a list is open to nobody.** Set one before you use it, or set what new
buckets get (`--tenant`). Only a cluster for development (`KISEKI_PROFILE=dev`, no TLS) leaves
its first tenant's buckets open, and a server of a single node cannot keep lists: there
everybody of a tenant may do everything but change rights, whatever the profile. A cluster
without TLS knows no tenant's admin, so nobody can set a list there: a bucket that is closed
stays closed.

**Do not keep what was stored under `KISEKI_PROFILE=dev`.** Everything that was made there
keeps a list that is open to `anyone` in the tenant, also after the profile has changed.

An entry for `every` identity, or for a named one or a group, is for who shows a token
([`identity-provider`](#identity-provider)) or, over S3, a key that was given for one. Of who
shows none, as with an access key or over NFS without a certificate for somebody or a Kerberos ticket, only the entries for `anyone` that allow
something count. Every entry that denies counts for them, whomever it names.

What is made in the bucket from then on gets a
list of its own, with the entries of this one that are for `files` or `directories`. It
keeps that list if you change the bucket's later. `kiseki-client rights` changes the list of a file or directory, on
a mount. So do not set a list to try it out in a bucket that you want to keep.

Somebody who comes with a Kerberos ticket belongs to no group that the cluster knows of: a ticket does not say it.
An entry that allows a group something does not count for them, and **one that denies any group something counts for
them**. `set` says so when it stores such an entry, and `chmod` can make one.

`show` prints what `set` reads, so a change is: show, edit the file, set.

```
change 1b4e28ba-2fa1-11d2-883f-0016d3cca427
deny group:https://idp.example#interns delete this,files,directories
allow every read,list,pass this,files,directories
```

- The first line names the change that made the list. If somebody has changed it since
  you looked, `set` is refused: show it again. A bucket that has no list has
  no such line, and `show` says what counts for it instead. A new bucket of a tenant with
  settings (`--tenant`, below) has a list from the start.
- Every other line is an entry: `allow` or `deny`; whom it is for (`anyone` with a
  credential of the tenant, `every` identity, `identity:ISSUER#SUBJECT` or
  `group:ISSUER#NAME`, with `%20` for a space and `%25` for `%`); the rights, out of
  `read`, `write`, `delete`, `list`, `add`, `pass` and `rights`, `none` or `all`; and what for:
  `this` bucket, the `files` and the `directories` that are made in it.
- The first entry that is for whoever asks, and names the right, decides. If there is
  none, the answer is no.
- A list with no entries is the one line `nobody`. A file without any is refused, so
  that one that was cut off does not close the bucket.
- `none` is for a group only, and `this`: `kiseki-client rights` shows it for the group of a file
  that may do nothing with it.
- A list has at most 64 entries and 8 KiB, and `set` refuses one that leaves no room for
  the entry that whoever makes a file or directory gets in its list.
- Lines that start with `//` are left out. `-` instead of a file is the standard input.

With `--tenant` the file has two lists: under `who-makes-buckets:` whoever has `add`
may make a bucket (each entry there names `add` and `this`), and under `new-bucket:` is what a new bucket's list has beside the
entry of whoever made it. Who makes one over S3 with an access key has no entry, because the
key does not say who they are. With `nobody` under `new-bucket:` such a bucket is shut to
everybody until you set its list. A bucket that an operator makes (`kiseki-admin topology
namespace-create`) gets the same list, without an entry for its maker.

Without these settings only the tenant's admin may make a bucket, unless the cluster runs
with `KISEKI_PROFILE=dev` and without TLS.
Over S3 nobody can show that they are the admin, so set them before the first
`CreateBucket`. A bucket's name can be taken once, by whichever tenant is first, and a
bucket cannot be removed yet: `DeleteBucket` answers 501. `ListBuckets` shows those that
were made over S3 since names are kept. A server of a single node can keep neither
settings nor names: there everybody in a tenant may make buckets, and `ListBuckets` shows
those made since it started.

**A bucket policy only narrows what the list gives, which differs from AWS**, where one can also
give rights. So a policy that was written for AWS may let fewer people in here. Both have to
allow a request, whether it comes over S3, NFS, a mount or the native API. A bucket without a
policy has no further limit.

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {"Effect": "Allow", "Principal": "*", "Action": "s3:*",
     "Resource": ["arn:aws:s3:::lab", "arn:aws:s3:::lab/*"]},
    {"Effect": "Deny", "Principal": {"Kiseki": "group/https://idp.example#interns"},
     "Action": "s3:GetObject", "Resource": "arn:aws:s3:::lab/patients/*"}
  ]
}
```

- A statement that denies wins. Otherwise one has to allow, so a policy that only denies
  lets nobody in.
- `Principal` is `"*"`, for anyone in the tenant, or `{"Kiseki": [...]}` with `every`,
  `identity/ISSUER#SUBJECT` or `group/ISSUER#NAME`. Nobody here is a principal of AWS.
- `Action` is `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:ListBucket`,
  `kiseki:ChangeRights`, or `s3:*` or `*` for all of them.
- `Resource` is the bucket or keys in it, with `*` only at the end. `s3:ListBucket` on the
  bucket is for all directories in it, and on keys for the directories among them, whose names
  end with a slash. As in AWS, `lab/*` is not the bucket itself: without `lab` nobody lists its
  root or changes its rights.
- `s3:GetObject` is about content. Size, time and type of an object are also for whoever may
  list its directory, over S3 too, where AWS refuses the `HEAD`.
- **A statement that denies counts for every request without an identity too**, whomever it
  names: with a long-lived access key, over NFS without a certificate for somebody, and with a certificate but no token. `set`
  says whom a policy shuts out.
- What is not understood is refused, and the answer names it: `Condition`, `NotPrincipal`,
  `NotAction`, `NotResource`, an action that Kiseki does not have. Nothing is left out silently.
- At most 20 KiB, white space aside, and 100 statements. The bucket needs a list first.
- `show` prints what `set` reads, or with `--json` the last change besides. `set` takes the
  place of whatever policy is there, and leaves the list. The tenant's admin can always
  change both.

Whoever has the right `rights` on the bucket can also read and set its policy over S3
(`PutBucketPolicy`); the list is for the admin alone. **Whoever has it can lift a policy too**,
if the policy lets them do `kiseki:ChangeRights` on the bucket itself.

Only the tenant's own admin may use these commands. A change is in the audit log, with
the bucket and without whom the list or the policy names. They take the same options as `access-key`.

### read-pins

```
kiseki-admin read-pins show <bucket>
kiseki-admin read-pins longest <bucket> <seconds>|none|default
```

How long a [read pin](grpc.md#read-pins) of the bucket may last. While there is one, the bucket's log
and the content of deleted objects stay, so a long pin costs space. The default is 300 seconds, which is
also the most. `none` lets nobody make one. What you set counts for pins that are made from then on; one that
is there keeps its time, except with `none`, after which no pin of the bucket answers.

Only the tenant's own admin may use these commands. They take the same options as `access-key`.

### compression

```
kiseki-admin compression show|on|off
```

Whether what the tenant writes is compressed before it is encrypted. It is off until the tenant's own admin
turns it on, for all of the tenant's buckets. It counts for what is written from then on; what is there stays as
it is, and everything is read as before. A piece that would not get shorter is stored as it is, and so is
everything up to 4096 bytes. So is a part of a multipart upload that is longer than 64 MiB: for uploads that are
to be compressed, set the client's part size to 64 MiB or less. After `off`, a node that is cut off from the
others can go on compressing for up to a minute. All nodes have to be upgraded before the first `on`.

The stored length then says how well the content compresses. Do not turn it on if somebody can put text of
their own into the same object as a secret, and can see how long stored chunks are. Where HIPAA applies nothing
is compressed: a bucket with that tag is left out, and a tenant that has the tag cannot turn it on.

These commands take the same options as `access-key`.

### client-keys

```
kiseki-admin client-keys show <bucket>
kiseki-admin client-keys accept|withdraw <bucket>     # the tenant's admin
kiseki-admin client-keys on|off <bucket>              # a cluster admin
```

Whether clients of a bucket may have the keys of what they read, and decrypt it themselves
([`kiseki-client get --decrypt-here`](#get)). It is off until the tenant's admin has accepted that a key which
a client keeps may outlive a crypto-shred, and after that a cluster admin has turned it on. Either can end it
alone: `withdraw` turns it off too, and after a new `accept` a cluster admin has to turn it on again. Whoever has
a key keeps it, and who recorded a sealed link can open what they have with it. A node that is cut off from the others can go on giving keys for up to a minute.

It is refused, and has no effect where it was on, while HIPAA applies to the tenant or to any of its buckets,
and for a tenant with [a key of its own](#own-key). `show` says so. A cluster of one node cannot turn it on.
All nodes have to be upgraded before the first `accept`.

Each answer with keys is on record as `read-sealed`, also where reads are not recorded. Once the tenant's keys
are shredded, these records do not say any more who it was: export them before. See the
[security model](../security/model.md#native-client-encryption).

These commands take the same options as `access-key`.

### quota

```
kiseki-admin quota show [<bucket>]
kiseki-admin quota set [capacity=<size>|none] [data-ops=<number>|none] [metadata-ops=<number>|none]
kiseki-admin quota set bucket <bucket> capacity=<size>|none
kiseki-admin quota clear [bucket <bucket>]
kiseki-admin quota show --cluster
kiseki-admin quota set tenant <id> [capacity=…] [data-ops=…] [metadata-ops=…]
kiseki-admin quota clear tenant <id>
```

How many bytes a tenant and each of its buckets may have, and how many operations a second a tenant may ask for. The first four are for the
tenant's own admin, the others for a cluster admin, who sets a ceiling and sees the ceilings, but not how much a tenant has. The lower of the two limits of a
tenant holds. Neither the tenant nor a bucket can be given more than what holds for the tenant at that time. A size is in bytes, or with
`K`, `M`, `G`, `T` or `P` (each 1024 of the one before; `5GiB` is the same as `5G`). Without a limit there is none.

- What counts is the length of the content, as the client wrote it: neither copies, nor compression, nor metadata. The parts of
  an upload that is not complete count too. What was deleted or replaced counts no more, except under a
  [retention hold](#keys), and where [HIPAA applies](../admin/key-management.md#what-hipaa-keeps): there each new version counts
  beside the ones that it replaces, and where HIPAA applies what was deleted counts too.
- What does not fit is refused with nothing changed: S3 answers 507 `QuotaExceeded`, a mount `EDQUOT` ("Disk quota
  exceeded"), NFS its own error for that, the native API `RESOURCE_EXHAUSTED`. What the server has taken from an NFS or a mount client it stores,
  also if the limit is lowered meanwhile. Deleting, and making a file shorter, always work, except that a shorter version under a hold needs room too.
- A limit below what is there removes nothing. It only lets nothing in.
- Each node judges by what it knows. Clients of several nodes together can get past a limit by what those nodes let in within about a second.
- A node that has not reached the others since it started does not know the limits. It answers "try again" to
  writes that need more room, also in a cluster where nobody has a limit.
- `show` prints the ids of buckets, not their names, and the parts of uploads that are not complete by themselves.
- Near a limit a write can take up to two seconds longer: before it is refused, the node makes sure that it is not behind.
- Writing over an object needs room for all of the new one, as both are there until it is stored. At the limit, delete the older one
  first. A file on a mount or over NFS needs room only for what it grows by.
- If somebody else changes a file while a program has written to it and not flushed yet, the flush can fail for the quota.

**Operations a second.** Reading, writing, sending a part and completing an upload are data operations, everything else (looking, listing,
making, renaming, deleting, changing attributes) is a metadata operation. Each request counts once, however long it is, also one that
is refused, but not one with a bad key or token. Over NFSv4 each operation of a COMPOUND counts, and up to four looks behind a change are let in together with it, so a second can have more metadata operations than the limit. To take a lease counts, to renew it or give it back does not.

- The limit is for the whole cluster. The nodes tell each other once a second how much was asked of them, and each lets in its part. When a tenant
  begins, or moves to other nodes, it can take a second or two until the parts fit, and more or less than the limit is let in. A tenant whose clients
  move between many nodes with many requests at a time is told to ask later more often than its limit says. A cluster that is cut in two lets in the limit on each side.
- What is too much is refused at once, and nothing was done: S3 answers 503 `SlowDown` with `Retry-After: 1`, the native API `UNAVAILABLE`, NFS
  tells the client to ask later. S3 and NFS clients do so by themselves.
- A mount asks again: a `write`, `fsync` or `close` waits for as long as it takes and does not fail for this. Anything else that is not let in for 30 s fails.
  While ten writes wait, the whole mount does.
- A limit of a few operations a second makes NFS and mounts very slow: opening one file takes several.
- A bucket has no such limits of its own.
- A node that does not hear from the others lets in the whole limit by itself, and one that has not reached the control plane since it started lets everything in.

Refusals are in the [records of operations](#operation-records), a change of a limit in the audit log. A server of a
single node has no quotas. All
nodes, and the clients that mount, have to be upgraded before the first limit is set.

These commands take the same options as `access-key`.

### cache

```
kiseki-admin cache show
kiseki-admin cache set <name>=<value>|default …
```

What clients may keep on a disk of the machine they run on. As the tenant's own admin these commands are about the
tenant; with `--cluster`, as a cluster admin, about all tenants. Neither sets the other's, and the stricter of both holds.
Where the cluster's admin has set nothing, the default is the most that a tenant gets: staging, for one, has to be turned on
with `--cluster` first.
`show` prints what is set and what holds.

| Name | What | Default |
|---|---|---|
| `enabled` | `on` or `off` | on |
| `modes` | `pinned` (fetched before a job, stays), `organic` (what is read stays while there is room), `bypass` (nothing stays); with commas between them | organic |
| `max-bytes` | the most for one mount, such as `10G` | 10G |
| `metadata-ttl` | for how long a client goes by what it knows of a file that is open, in milliseconds | 5000, which is also the most |
| `staging` | `on` or `off`: whether data can be fetched before a job | off |

- Whatever is set, nothing is kept where HIPAA applies or reads are recorded.
- A client that is mounted hears of `enabled=off` within two minutes, or, if no node answers it, loses its cache after six. Anything else counts from the next mount.
- A cluster of a single node has no policies, and nothing is kept there: the node cannot tell whether it may be.
- Upgrade all nodes before you set the first one.

These commands take the same options as `access-key`.

### advisory

```
kiseki-admin advisory show
kiseki-admin advisory state enabled|draining|disabled
kiseki-admin advisory limits <name>=<number>|default …
kiseki-admin advisory allow priority=interactive|batch|bulk|default profiles=<name>,…|default
```

Whether the tenant's jobs may use the advisory service (workflows, hints, telemetry), and how much of it. Reads and
writes of data are the same with and without it. As the tenant's own admin these commands are about the tenant; with
`--cluster`, as a cluster admin, about all tenants. Neither sets the other's, and the stricter of both holds.
`show` prints what is set and what holds.

- `draining` lets no new workflow begin, and one that is there goes on until its phase ends, with its hints and
  subscriptions. The TCP stream of hints ends at once. **It cannot be taken back:** the only way to `enabled` is through
  `disabled`, which ends every workflow.
- `disabled` ends all of them. It comes after `draining`; only a cluster admin may go there at once.
- After `enabled` again, jobs declare new workflows. An old one keeps its place until its end is in the audit log,
  so for some seconds, or a minute if many tenants had many, a job can be told that there are too many.
- The limits, each for one tenant at one node:

| Name | What | Default |
|---|---|---|
| `hints` | hints a second | 100 |
| `workflows` | workflows at a time | 10 |
| `phases` | phases of one workflow | 1024 |
| `prefetch-bytes` | bytes a second that prefetch hints may name | 256 GiB |
| `subscriptions` | telemetry subscriptions at a time | 4 |

- `allow` says what jobs may ask for: the highest priority, and the profiles a workflow may have (`ai-training`,
  `ai-inference`, `hpc-checkpoint`, `batch-etl`, `interactive`). By default all of them. What is left out stays as it is.
  A workflow keeps what held when its phase began. Its next phase does not begin if its profile, or a priority that it
  asked for in this phase, is not allowed any more.
- Whatever is allowed, a hint that an object may go early is refused while a retention hold covers it (`retention-hold`, above).

A tenant is refused more than the cluster gives. The defaults are also what the cluster gives until a cluster
admin says otherwise. A change holds from the next second. A node that is cut off from the others goes by what it
knows for up to a minute, and then answers `UNAVAILABLE`. A server of one node has no such settings. They take the
same options as `access-key`.

### operation-records

```
kiseki-admin operation-records show
kiseki-admin operation-records reads on|off [<bucket>]
kiseki-admin operation-records first on|off
kiseki-admin operation-records read <from> [<to>]
kiseki-admin operation-records hold show|on|off [<tenant>]
kiseki-admin operation-records limits show
kiseki-admin operation-records limits [node <id>] [<n> days] [<n> percent]
kiseki-admin operation-records limits events <n> days
kiseki-admin operation-records pipeline show|on|off
kiseki-admin operation-records pipeline off <tenant>
kiseki-admin operation-records receive <directory> [once]
kiseki-admin operation-records pipeline give-up <node> <segment>
kiseki-admin operation-records pipeline waiting
```

Which records the audit log gets of what is done with your tenant's data, and the records themselves, for its admin.
It takes `--control`, `--ca`, `--cert` and `--key` as [`access-key`](#access-key) does.

Writes, creates, renames, deletes, changes of attributes and rights, and refusals are always recorded.

- `reads on`: reads, listings and lookups too, for the whole tenant or for one bucket. They can be many more
  than everything else. A tenant or bucket with a HIPAA tag has them recorded in any case, and `show` says so.
- `first on`: nothing is done before the audit log has a record of it, reads included. Each
  operation then waits for the audit log once, and **is refused while the audit log cannot be reached**. Without
  it a record follows within seconds, and is lost if the node's disk is lost before that.

`show` prints the ids of buckets, not their names. Each turn of a switch is itself recorded. Every node goes by it within
seconds. A server of a single node has no such settings.

`read` prints the records of requests that ended at `<from>` or later and before `<to>`, one line each. Times are in
UTC, `2026-12-28T17:00:00Z` or a day alone; without `<to>` it goes on to now. The records come node by node, in the order
in which the requests ended there. `--json` prints one object for each line.

```
// node 2: complete to 2026-12-28T17:31:10.204Z
// node 2: 2026-12-28T16:02:11.000Z to 2026-12-28T16:02:19.480Z: the node crashed: an unknown number of records is missing
2026-12-28T17:30:58.112Z s3 write done bucket=… object=… bytes=4096 by="…" identity="ann" of "https://idp.example" #1798479000012
```

- A record has the ids of the bucket and the object, not their names.
- A line with `//` says up to when a node's records are there, and what is missing of them. What was done in the last seconds
  comes later.
- The fourth field says how it ended: `done`, `not-permitted`, `not-there`, `conflict`, `invalid`, `unavailable`, `failed`,
  `over-quota`; `in-part` if something was changed before it failed, and `unknown` if the node cannot tell whether anything was.
- `over-quota`: the tenant's [quota](#quota) did not allow it. Refusals of the same operation in the same bucket to the same
  identity that a node gets within a fifth of a second or less are one line, and `refusals=` says how many.
- `advisory hint`: so many hints of one workflow (`hints=100`) ended like this within about a second: `done` were taken, `unavailable`
  were over your tenant's limit, `invalid` were too large or no hints. Hints over the framed TCP stream name no workflow.
- `begun`: the record was made before the operation. How it ended is in the record that has `begun=#` with its
  number; if there is none, it is not known.
- `identity=sealed`: the tenant's key was destroyed, or it was away when the record was made. The record stays, and who it was
  is not to be had.
- If something is missing or cannot be read, or a node's records are not yet complete to `<to>`, the command prints what it has and
  ends with an error. `nothing yet` is a node that has never handed over a record: what was done there is not in the log.
- A node answers a tenant once at a time, and four tenants (`RESOURCE_EXHAUSTED` for more). An answer of which nobody takes anything
  for a minute is ended.
- `what ended before … was removed: its time was over, or there was no room`: records of that node have left the audit log. Asking for a time before that
  ends with an error too.

A record leaves when it is older than 30 days, or earlier, the oldest first, when the records that a node wrote take more
than 1% of its capacity. A cluster admin sets other limits with `limits`: `limits 90 days`, `limits 0.5 percent`, and with `node 3`
in front for the records of one node, whose own limits then count instead of the cluster's. At least 1 day, and 0.1 to 10
percent. **A lower limit counts only for records that are made after it was set**, so nobody can use it to remove the record of what they did.

What the audit log keeps besides the records of operations (keys, logins, admin actions, policies, workflows: `kiseki-admin audit query`
shows them) leaves after 1 year. `limits events 730 days` sets that for the cluster, to 90 days at least and 3653 at most. A lower limit counts here too only for
what comes after it, and a higher one for all that is there. For a tenant with the `hipaa` tag, or with a namespace that has it, they stay for 6 years,
or the limit if that is longer, also after the tag is gone. Those of no tenant stay as long as the longest of any tenant's, and none
of them leaves while there is a hold of any tenant.
Of a tenant with a pipeline none leaves before the receiver has it. The age counts from a time that
the nodes agree on about once a day, so they can stay a day longer. A server of one node never removes any.

`hold on` keeps all records of a tenant, whatever the limits say. The tenant's admin sets it for the own tenant, a cluster admin
names the tenant. Each lifts only their own hold: with both set, records stay until both are lifted. The answer says since when it holds
and what had already been removed. What a hold keeps does not count towards the 1%. A change of the limits, and each hold that is set or lifted, is recorded.

With the `pipeline` on, no record of your tenant, of an operation or of what else the audit log keeps for it, leaves the audit log before your receiver has said that it has it. A
receiver is any program that calls `FetchOperationRecords` and `ConfirmOperationRecords`; `receive` is one that comes with
kiseki. It writes the records into files of JSON lines in `<directory>`, as `read --json` prints them, confirms what is on
the disk, and asks again every minute. With `once` it ends when there is nothing more, and with an error if that is not all. Without
it, it ends only if somebody has to do something: the pipeline is off, the certificate is not one for this, or the disk refuses. What
else goes wrong it prints, and tries again. Give it more than one address with `--control`; it goes on with the next one.

- A file that ends in `.jsonl` is whole. Take files away as you like; the receiver never reads them again. Only its owner can read it.
- **Give each tenant a directory of its own**: the lines do not say whose they are.
- What admins did in your tenant, keys, logins and workflows come first, each a line with `event`, its number. These numbers go up one by one; if one is missing, an earlier file has it;
  a line with `events_after` says which one comes next and up to when older ones had been removed.
- A record can come twice: tell it by `node`, `sequence` and `at`, or by `event`. The last line about a gap that begins at the same time replaces
  the earlier ones.
- **Run one receiver for a tenant.** What one confirms another may never get.
- **Give it a certificate of its own**, with the tenant's SAN, `OU=audit-receiver` and a name. With it one can fetch and confirm these records, and see how far the
  pipeline is, but not turn it, give anything up, read data or change anything. The certificate of the tenant's admin works too, and can also destroy the tenant's key.
  Issue the new kind only when all servers are upgraded.
- While no receiver comes, records stay beyond their 30 days, until your tenant has no more room for records. Then new ones are missing, and
  the audit log says so. `pipeline show` says up to when each node's records are confirmed, up to which number the events, and by whom last.
- If records of a node cannot be read, nothing after them is confirmed either. Most often that passes. If it does not, `pipeline give-up` goes
  on without that one segment; the receiver names it, and the next file has a line with `"given_up": true` in the place of its records. To give one up, and to turn the pipeline on or off, is recorded.
- Off and on again begins from the beginning.
- `pipeline waiting` is for a cluster admin: for which tenants how much waits, and since when. They cannot turn a tenant's pipeline off, unless the tenant is gone: its key
  is destroyed, and its receiver has confirmed nothing for 7 days. Then `pipeline off <tenant>` does it, and is recorded with the admin's name. **What had waited is not kept for the receiver any more**: records that are
  older than the limit, or have no room, leave within minutes. If they are still needed, set `hold on <tenant>` first.

### tenant

```
kiseki-admin tenant list
kiseki-admin tenant create-org "Acme Corp" --tag hipaa
kiseki-admin tenant describe <tenant-id>
kiseki-admin tenant describe
kiseki-admin tenant namespaces
kiseki-admin tenant namespaces <tenant-id> --access-request <request-id>
```

What the cluster calls its tenants, and the compliance tags that they started with. All nodes have
the same, also after a restart. These commands take the same options as `access-key`.

- **A tenant needs no record here.** It is a tenant because of its certificate. A record gives it a name in the list, and tags.
- `create-org` is for a cluster admin. It prints the tenant's id, and the SAN that its certificates need. Tags are `hipaa`, `gdpr`, `revfadp` and
  `swiss-residency`; give `--tag` once for each. **They cannot be taken back, and not be added later.**
- Names are 1 to 128 bytes, and no two organizations have the same one. A cluster keeps 4096 at most. A name cannot be changed, and a record not be removed;
  what ends a tenant is the destruction of its key (`keys shred`).
- Who administers the cluster sees all names. The audit log has the id only.
- `list` is for a cluster admin. A tenant without a name there got its tags from a version before this one.
- `describe` shows a tenant's admin its own record, and a cluster admin anybody's.
- `namespaces` shows a tenant's admin its own, with the names of the buckets. A cluster admin sees their ids, numbers of shards and tags, and only with an access
  request that it made itself and that the tenant approved (`access`, below). The tenant's audit trail says that it looked.
- A bucket is made with [`bucket make`](#shards--forwarding), or over S3.
- If `create-org` cannot say whether it was done, look at `tenant list`: if the name is there, it was made.
- Projects and workloads are not built: nothing that a client sends names one.
- A server alone, without a control plane, keeps no organizations. All nodes have to be upgraded before the first `create-org`.

### access

```
kiseki-admin access request <tenant-id>
kiseki-admin access request <tenant-id> --namespace <namespace-id> --read-write --hours 8
kiseki-admin access approve <request-id>
kiseki-admin access deny <request-id> --reason "not during the trial"
kiseki-admin access list
```

A cluster admin asks a tenant to let it see what is the tenant's, and the tenant's admin answers.
These commands take the same options as `access-key`; the certificate says who asks and who answers.

- `request` prints the id of the request. Without `--read-write` it is for reading, without `--hours` for 24 hours; 720 is the most.
  The time begins when the tenant's admin approves. With `--namespace` it is for that one only.
- An approval holds on every node, and ends by itself. It opens `tenant namespaces`, for who asked and for nobody else, and the
  [record of an object](rest.md#reads-of-a-tenants-data) over HTTP. There one signs in with a token, and the node cannot tell who it is.
- `list` shows a cluster admin what it asked for itself, and a tenant's admin what the tenant is asked: by whom, for what, and until when.
- An answer cannot be changed. To a tenant, a request that is another's is as one that does not exist.
- Requests and answers are in the tenant's audit trail.

### config show

```
kiseki-admin config show                  # local node
kiseki-admin config show --node 2         # peer node 2
kiseki-admin config show --all            # every peer
```

### Global flags

| Flag | Effect |
|------|--------|
| `--endpoint URL` | Override KISEKI_ENDPOINT for one invocation; only for the commands over HTTP |
| `--json` | Emit raw JSON for every subcommand (machine-parseable) |
| `--version` / `-V` | Print version and exit |
| `help`, `-h`, `--help` | Print usage and exit |

---

## kiseki-client

The native client binary provides FUSE mounts, staging bookkeeping,
cache management, a load generator (`bench`), and lightweight
diagnostics for compute nodes. See [FUSE Mount](../guide/fuse-mount.md)
and [Client Cache & Staging](../guide/client-cache.md) for what ships and
what is designed but not built.

### mount

```
kiseki-client mount --endpoint kiseki://host:9103 --mountpoint /mnt/kiseki
kiseki-client mount --seeds host1,host2,host3 --mountpoint /mnt/kiseki
kiseki-client mount --in-memory --mountpoint /mnt/kiseki
```

An `http(s)://` endpoint (the S3 listener) is refused for a mount: its
writes would be fast-acked and its reads not POSIX-consistent (ADR-047
F-3, I-V3).

On a cluster that has TLS, give the cluster's CA, the tenant's
certificate and its key: `--ca`, `--cert`, `--key`, or
`KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH`. The certificate
says which tenant is mounted. `--namespace <name>` picks the bucket
(default `default`). `--token-file <file>`, or `KISEKI_TOKEN_FILE`, says who the mount is
inside the tenant: the file has a token of the tenant's identity provider
([Who the mount is](../guide/fuse-mount.md#who-the-mount-is)).

Other flags: `--read-only`, `--read-write`, and `--cache-dir`, `--cache-mode`
and `--cache-max` for a [cache on this machine's disk](../guide/client-cache.md). `--seeds` takes precedence over
`--endpoint`: each seed is tried in turn, and the first that accepts
wins.

> **Warning** — without a certificate the mount sends file data in
> plaintext over plaintext TCP; a cluster that has TLS refuses it (see [FUSE Mount](../guide/fuse-mount.md)).

### rights (client)

```
kiseki-client rights show <path>
kiseki-client rights set <path> <file>       # - for the standard input
kiseki-client rights apply <path>
kiseki-client rights owner <path> identity:<issuer>#<subject>
kiseki-client rights group <path> group:<issuer>#<name>
```

Shows and changes the rights list of a file or a directory, without a mount. It takes
`--endpoint kiseki://HOST:PORT`, `--namespace`, `--ca`, `--cert`, `--key` and `--token-file` as
`mount` does. The lines of a list are those of [`kiseki-admin rights`](#rights). See
[Modes and owners](../guide/fuse-mount.md#modes-and-owners).

### Diagnostics (HTTP scrapers, no FUSE required)

```
kiseki-client whoami [--endpoint URL]
kiseki-client quota [--endpoint URL]
kiseki-client topology [--endpoint URL]
kiseki-client --version
```

The client sends no token. `whoami` and `topology` hit
admin-tier routes and work only against servers running with
`KISEKI_ADMIN_AUTH_DISABLED=true`. `quota` scrapes `/metrics`, which is
open. A tenant's namespaces are shown by [`kiseki-admin tenant namespaces`](#tenant).

### get

```
kiseki-client get <bucket>/<name> [<file>] [--decrypt-here [--sealed-link]]
                  <--endpoint, --ca, --cert, --key and --token-file as for mount>
```

Reads one object, into a file or to the output. The file is there when all of the object is, and an older one of
that name stays until then. With `--decrypt-here` the nodes send the object as it is stored, with the keys of its
pieces, and this program decrypts it. That relieves the nodes, and makes a single client no faster, since it does
the work that they save. It needs TLS, and a bucket for which [two admins allow it](#client-keys). If it is
refused the command fails; it does not read the object in another way.

With `--sealed-link` only the keys come over TLS, and the sealed content over the node's
[sealed link](../admin/configuration.md#sealed-link), a connection without TLS. Each piece is checked against what
came over TLS, so nobody on the way can read or change it. It needs a certificate with an ECDSA key on P-256. Tested
over TCP, never run on CXI; without such a card it is not worth the trouble. If the node has no sealed link, or it
refuses this client, the command fails.

The command ends with an error if the object is replaced while it is read, or if an answer of up to 64 MiB takes
longer than a minute.

### stage

```
kiseki-client stage --dataset <path> [--dataset <path> …] --cache-dir <directory>
                    [--cache-max <bytes>] [--timeout <seconds>] [--daemon]
                    <--endpoint, --ca, --cert, --key, --token-file and --namespace as for mount>
kiseki-client stage --cache-dir <directory> [--pool <id>] --status | --refresh |
                    --release <path> | --release-all
```

Fetches all files below the paths into a pool in the cache directory, writes the pool's id, and waits for
the mount that has it in `KISEKI_CACHE_POOL_ID`. With `--daemon` the command ends once all is staged, and
a program in the background waits. The second form asks whoever has the pool. A path is named to
`--release` as it was to `--dataset`. See [Client Cache](../guide/client-cache.md#staging).

It ends with 0 once a mount has the pool, all was released, or a signal stopped it, and with 1 if nothing
was staged or the pool had to go because of the key or the policy.

### cache

```
kiseki-client cache --scrub <directory>
```

Removes the pools in a cache directory that no mount holds any more, as far as this user may. A mount
does so for its own user when it starts; see [Client Cache](../guide/client-cache.md#what-is-on-the-disk).

### bench

```
kiseki-client bench --help
```

PUT/GET workload driver against an external cluster (`--shape`,
`--binding tcp|grpc`, `--concurrency`, `--object-size`,
`--duration-secs`, …). Run `kiseki-client bench --help` for the full
flag list.

### version

```
kiseki-client version
```

Print the client version.

---

## Environment variables (kiseki-client)

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_CACHE_POOL_ID` | none | The pool that `stage` has for this `mount` |
| `KISEKI_ENDPOINT` | `http://localhost:9090` | Endpoint for the diagnostics subcommands |
| `KISEKI_NATIVE_GATEWAY_POOL` | `16` | Native connection pool size for `mount` |

---

## Exit codes

`kiseki-admin` and `kiseki-client` use only these:

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Error (including connection, authentication and RPC failures) |
| 2 | Invalid arguments |
