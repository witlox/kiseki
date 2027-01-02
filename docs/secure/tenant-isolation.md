# Tenant Isolation

A tenant is an organization whose data nobody else may see. What makes it one is its certificate: every
credential belongs to exactly one tenant, and every bucket does too. This page says what two tenants of one cluster can know of
and do to each other, and what runs in common.

## What is separate

| | How |
|---|---|
| Data | A request acts for the tenant of its credential. For a bucket of another tenant the answer is the same as for one that does not exist |
| Keys | Each tenant has a key of its own, kept by the keyservers or, for its own half, [by the tenant](tenants-own-key.md). Data of two tenants is never sealed with the same key |
| Content that is equal | It is stored once within a tenant, and never shared between tenants. No id tells that another tenant has the same content |
| Logs and shards | A shard has the data of one tenant |
| Rights, identity providers, S3 keys | Set by each tenant's admin, and only for its own |
| Records | A tenant's admin reads its own. Names are not in them |
| Caches on clients | A pool is of one tenant, one identity and one mount, sealed with a key in the mount's memory |
| Quotas | Bytes and operations a second for each tenant, [once they are set](../reference/cli.md#quota) |

## What is shared

- **The storage nodes.** One process serves all tenants and has the keys of each that it serves in its memory. Somebody who
  takes over a node, or has root on it, gets at all of them. If that is not acceptable for a tenant, give it a cluster of its own.
- **Disks, network and processors.** A busy tenant slows down others. Without a quota it can also fill the cluster. There is no promise of a
  speed for a tenant.
- **Names of buckets.** A name is there once in the whole cluster. If somebody else has it, making a bucket answers
  `BucketAlreadyExists`. So choose names that give nothing away.
- **The network.** All tenants use the same addresses and ports. Kiseki knows nothing of VLANs; separate tenants there by other
  means if you need it.
- **NFS** serves the cluster's first tenant only. See [NFS](../clients/nfs.md).

## What an admin of the cluster sees

With the admin's certificate: the ids of tenants and buckets, sizes, numbers of objects and shards, tags, quotas, and the names of
organizations. Not the names of buckets or files, and no content.

To see more they ask, and the tenant's admin decides:

```bash
kiseki-admin access request <tenant-id> --hours 4         # the cluster admin
kiseki-admin access list                                  # the tenant's admin: who asks for what
kiseki-admin access approve <request-id>
```

An approval is for reading, for whoever asked, and ends by itself. It opens the list of the tenant's buckets and the
metadata of an object, never content. Requests, answers and looks are in the tenant's audit trail.

What they can do to a tenant without asking: set its quota, set and lift holds, put the cluster into
maintenance, and destroy the tenant's key with a second admin, if the tenant's admin does not object within 24 hours
([break-glass](retention-and-shred.md#a-cluster-admin-break-glass)).

## Within a tenant

Tenants are kept apart by keys; people inside one tenant are kept apart by [rights lists](identities-and-rights.md), which the
nodes judge. That is weaker: the nodes can open all of the tenant's data, and quotas, speed and the space that equal
content saves can tell one person of what another one does. Who must not learn even that needs a tenant of their own.

There is no level between tenant and bucket: projects and workloads do not exist as things with settings.

## Compliance

| Law | What Kiseki has for it |
|---|---|
| HIPAA | The tag [`hipaa`](retention-and-shred.md#what-hipaa-keeps): deleted data and the tenant's events stay for six years, all reads are recorded, reads are never older than 2 s, no compression, no copies on clients' disks |
| GDPR, revFADP | Deletion of a tenant by [destroying its key](retention-and-shred.md#crypto-shred), which is refused until somebody has decided about retention. Nothing keeps data in a country: a cluster is where its machines are, and it copies data to no other cluster |

No release is a [FIPS build](model.md#fips), and **nothing makes a backup** of the data: see [Backup](../operate/backup.md).
