# Retention and Deleting a Tenant

| You want to | Use |
|---|---|
| keep what is deleted, for as long as you say | a [retention hold](#retention-holds) |
| keep what is deleted for six years, because HIPAA asks for it | the tag [`hipaa`](#what-hipaa-keeps) |
| make all data of a tenant unreadable for ever | [destroy its key](#crypto-shred) |

Without any of these a deleted object is gone: its space is freed after
`KISEKI_CHUNK_RECLAIM_GRACE_S`, and nobody can bring it back.

## Retention holds

A cluster admin sets and lifts them:

```bash
kiseki-admin retention-hold set case-2231 bucket trials --reason "inquiry 2231" \
  --control node1:9100,node2:9100,node3:9100 --ca ca.pem --cert admin.pem --key admin.key
kiseki-admin retention-hold list                 # by ids, with the same options
kiseki-admin retention-hold release case-2231
```

`tenant <tenant-id>` in place of `bucket trials` holds all that a tenant has.

- While there is a hold no node frees a chunk that it covers, whatever is deleted. **The disks fill
  up** accordingly.
- A hold keeps what is there when it is set. What was deleted and freed before is gone.
- After the release what was deleted meanwhile is freed.
- A hold named `hipaa-tag` in the list comes from the tag and cannot be released.
- It is about content. Records have [a hold of their own](audit.md#how-long-records-stay).
- Setting and lifting are in the audit log.

## Tags of a law

A tenant or a bucket gets a tag when it is made, never later, and **no tag can be taken away**:

```bash
kiseki-admin tenant create-org "Acme Clinic" --tag hipaa
kiseki-admin topology namespace-create trials --tenant <tenant-id> --compliance gdpr
```

| Tag | What it does |
|---|---|
| `hipaa` | Keeps what is deleted for six years ([below](#what-hipaa-keeps)). Has all reads recorded, and the tenant's audit events kept for six years. A read over S3 or the native API is never older than 2 s. No client may keep a copy on its disk |
| `gdpr`, `revfadp` | The tenant cannot be shredded before somebody has set a hold, or said that none is needed. They set no time by themselves, because neither law names one |

A tag sets these rules. Whether you comply with the law depends on more than that.

### What HIPAA keeps

Where HIPAA applies, by a tag of the bucket or of the tenant, what is deleted or replaced stays on the
disks for six years. No client can read it any more. The tenant's admin sees it with
[`kiseki-admin unnamed list`](../reference/cli.md#unnamed), and can store it under a name again if it has
no more than 256 MiB.

- **Nobody can end that early**: not the tenant, not its admin, not a cluster admin.
- **The space does not come back for six years.** Every version of a file that is written over stays in
  full, and counts for the [quota](../reference/cli.md#quota). Put the tag on a bucket of documents and
  not on a scratch directory or one with checkpoints.
- The space comes back after six years by itself, from the node that leads the shard, and only while its
  clock agrees with those of more than half of the other nodes.
- The six years begin at the time that the clocks of the nodes say together, which is the one in the
  middle. A node that has not heard the others yet, or for a minute, refuses to delete or
  replace anything there until it has.
- All nodes must have a version that knows this rule before the tag is used: what is deleted through an
  older one is not kept.

## Deleting a tenant: crypto-shred {#crypto-shred}

Destroying a tenant's key makes everything that it has stored unreadable, for everybody and for ever. It is the
only way to delete a tenant. **It cannot be undone.**

### Before you begin

- **A shred gives no space back.** The data stays on the disks, unreadable, and nothing can remove it
  once the key is gone. If you want the space, delete the objects first, and wait until they are freed.
- **Set the holds first**, if the data must be kept. A hold that is set later comes too late for
  what was deleted and freed by then. HIPAA needs none.
- All keyservers must have the same version: an older one destroys without asking about holds, and
  does not erase the key from its disk.
- If the tenant has [its own key](tenants-own-key.md), it has to destroy that one too, at its
  provider (`vault delete transit/keys/<name>`). Kiseki does not do it.

### The tenant's admin

```bash
kiseki-admin keys shred <tenant-id> \
  --keyserver ks1:9400,ks2:9400,ks3:9400 \
  --ca ca.pem --cert tenant-admin.pem --key tenant-admin.key
```

It asks for the tenant's id again, unless you say `--yes`. The certificate needs the tenant's SAN
and `OU=tenant-admin`; an ordinary certificate of the tenant is refused.

### A cluster admin: break-glass

For a tenant whose admin cannot be reached. Each step is done with the caller's own certificate:

```bash
kiseki-admin keys break-glass propose <tenant-id> --reason "contract ended"   # a cluster admin
kiseki-admin keys break-glass approve <request-id>                            # a second one
kiseki-admin keys break-glass respond <request-id> --acknowledge              # or --object; the tenant's admin
kiseki-admin keys break-glass execute <request-id>
```

- If the tenant's admin acknowledges, it can be run at once.
- If they object, this request never runs.
- If they say nothing, it needs the second admin and 24 hours
  (`KISEKI_KEYSERVER_SHRED_WINDOW_SECS`; `production` takes no less).
- It can be run for 30 days after that. Then propose it again.

### What has to be retained stops it

Before it destroys a key the keyserver asks the storage cluster about the tenant's buckets. If one that
has the tag `gdpr` or `revfadp`, by itself or from the tenant, is under no retention hold, the shred is
refused, and the message names one of them.

- With a hold it goes through.
- `--without-hold-check --reason TEXT` shreds all the same. In break-glass that is part of the proposal, and
  who approves or acknowledges has to say `--without-hold-check` as well. Both are in the tenant's audit
  trail.
- With `hipaa` as the only tag the shred goes through: HIPAA makes a hold by itself.
- The keyserver asks the nodes in `KISEKI_KEYSERVER_AUDIT_ADDRS`. If none answers, or if the cluster has no
  bucket of the tenant, the shred is refused unless it is told to go without the check. The
  keyserver's log says which node said what.

### What happens then

| When | What |
|---|---|
| at once | The keyservers overwrite the key on their disks, each when it hears of the shred. One that is away does so when it is back |
| within `KISEKI_TENANT_KEY_TTL_SECS` (60 s, at most 300) | Storage nodes forget the key, and refuse the tenant |
| within 30 s, or 300 s for one that is cut off | Mounts and client caches drop what they have read |
| never | The space comes back |

Look in the audit log: the shred has a record before and one after it
([records of key operations](keys.md#audit-records-of-key-operations)). If the command got no answer,
look there before you repeat it.

### What a shred does not reach

- **Backups of the keyservers' disks** that were made before. They still have the key. Destroy them, or the
  tenant's data can be read with them.
- **What somebody has read and kept**: a program's memory, a copy outside Kiseki.
- **The medium itself.** On a file system that does not write in place (btrfs, ZFS), and inside an SSD, the
  old block stays until it is used again. Use ext4 or XFS for keyservers.
- A keyserver that was taken out of the group and never came back. Destroy its disk.
- Records in the audit log stay. Who did something in them is sealed with the tenant's key and cannot be
  read any more. If the tenant had a receiver for its records, see
  [when the tenant is gone](audit.md#when-the-tenant-is-gone).
