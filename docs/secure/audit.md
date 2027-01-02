# Audit Records

Kiseki records what is done with data, keys, rights and the cluster in a log of its own. That log is
replicated like the data, is only added to, and no command changes a record. This page says what is in it, how to read it, how
long it stays, and how a tenant takes its records out.

There are two kinds:

| | Operation records | Events |
|---|---|---|
| About | what is done with a tenant's objects and files | keys, rights, settings, holds, access requests, workflows, devices, nodes, shards |
| Read by | the tenant's admin: `kiseki-admin operation-records read` | a cluster admin: `kiseki-admin audit query`; a tenant gets its own through the [pipeline](#taking-the-records-out) |
| Stay for | 30 days, or until they take 1 % of the capacity | 1 year |

Records name a bucket and an object by their ids, never by name. Who did something in an operation record is sealed with the tenant's key.

## What is recorded

**Always:** writes, creates, renames, deletes, changes of attributes and rights, and everything that was refused, over
every protocol. And before it takes effect: each change of a key, a right, a policy, a hold, a tag or a setting, and each
approved look of a cluster admin at what is a tenant's. If such a change cannot be recorded, it is not made.

**If the tenant's admin asks for it:** reads, listings and lookups.

```bash
kiseki-admin operation-records reads on            # or: reads on <bucket>
kiseki-admin operation-records show
```

They can be many more than everything else. Where HIPAA applies they are recorded in any case.

**An operation's record comes a few seconds after it**, and is lost if the node's disk is lost before that. If each
operation must wait for its record, turn on `operation-records first on`. Then **nothing is done while the audit log cannot
be reached**.

Failed connections are recorded for the native API, and not for every protocol. Hints to the
[advisory service](../develop/grpc.md#workflowadvisoryservice) are counted, not recorded one by one.

## Reading them

As the tenant's admin, with `--control`, `--ca`, `--cert` and `--key` or the variables of
[identities and rights](identities-and-rights.md):

```bash
kiseki-admin operation-records read 2026-12-28T16:00:00Z 2026-12-28T18:00:00Z
```

```
// node 2: complete to 2026-12-28T17:31:10.204Z
2026-12-28T17:30:58.112Z s3 write done bucket=… object=… bytes=4096 by="…" identity="ann" of "https://idp.example" #1798479000012
```

Lines with `//` say up to when a node's records are there, and what is missing. If anything is missing the command
ends with an error. What each field means is in the [reference](../reference/cli.md#operation-records).

As a cluster admin, for the events of the cluster:

```bash
kiseki-admin audit query --type key-rotation --limit 50
```

This goes over HTTP to port 9090 of one node. A tenant's own events are shown there only if the server runs with
`KISEKI_AUDIT_CROSS_TENANT_READ=true`, and that look is recorded for the tenant.

## How long records stay

| | By default | To change it, as a cluster admin |
|---|---|---|
| Operation records | 30 days, or until those of one node take 1 % of its capacity | `kiseki-admin operation-records limits 90 days`, `limits 0.5 percent` |
| Events | 1 year | `kiseki-admin operation-records limits events 730 days` (90 to 3653) |
| Events of a tenant with HIPAA | 6 years at least | |

- **A lower limit counts only for records that are made after it was set**, so nobody can use it to remove the record of
  what they did.
- `operation-records hold on` keeps all records of a tenant, whatever the limits say. The tenant's admin and a cluster admin
  each set and lift their own.
- A server of a single node never removes events.

## Taking the records out

A tenant can have its records, and its events, delivered to a program of its own. While that is on, none leaves the audit log before the
program has said that it has it.

What you need: a machine that reaches the storage nodes, a directory on a disk, and a certificate for it with the tenant's
URI, `OU=audit-receiver` and a name. That one can fetch records and nothing else. The admin's certificate works too, and can also destroy
the tenant's key, so do not put it there. **Issue the receiver's only when all servers are upgraded.**

```bash
# once, as the tenant's admin
kiseki-admin operation-records pipeline on

# on the receiver's machine, as a service
kiseki-admin operation-records receive /var/lib/kiseki-audit/acme \
  --control node1:9100,node2:9100,node3:9100 \
  --ca ca.pem --cert receiver.pem --key receiver.key
```

It writes files of JSON lines. One that ends in `.jsonl` is whole, and you can take it away.

- **Run one receiver for a tenant, with a directory of its own.** What one confirms another may never get, and the lines do
  not say whose they are.
- `pipeline show` says up to when each node's records are confirmed, and by whom last. Watch that it goes on.
- If no receiver comes, records stay beyond their time until the tenant has no more room for them. **Then new ones are
  missing**, and the audit log says so.
- If one part cannot be read, nothing after it is confirmed. Most often that passes. If it does not,
  `pipeline give-up <node> <segment>` goes on without it, and leaves a line in its place.
- A record can come twice, and off and on again begins from the beginning. Tell records apart by `node`, `sequence` and
  `at`, and events by `event`.

### When the tenant is gone

After a [shred](retention-and-shred.md#crypto-shred) nobody may come for the records any more. Once the tenant's key is
destroyed and nothing was confirmed for 7 days, a cluster admin can turn its pipeline off:

```bash
kiseki-admin operation-records pipeline waiting            # which tenants, how much, since when
kiseki-admin operation-records pipeline off <tenant-id>
```

What had waited leaves then within minutes, if it is older than the limit. If it is still needed, set `hold on <tenant-id>` first.

## What the log does not say

- What a cluster admin with root on a node read from its memory or its disks.
- What happened under the `dev` profile without TLS: everybody is the same there.
- Who somebody was, if they came with an access key or the tenant's certificate alone: then only the credential is known.
- Anything of a node's last seconds before its disk was lost, except with `first on`.
- It is not signed for others: to prove it to somebody else, take the records out and keep them where no admin of the
  cluster can change them.
