# ADR-009: Audit Log Sharding and GC

**Status**: Accepted
**Date**: 2026-04-17
**Context**: B-ADV-1 (audit log scalability)

## Decision

The audit log is **sharded per tenant** with its own archival lifecycle.

### Architecture

```
Audit subsystem:
  ├── Per-tenant audit shard (append-only, Raft-replicated)
  │   └── Contains: tenant events + relevant system events
  │   └── GC: events archived to cold storage after retention period
  │   └── Retention period: set by compliance tags (e.g., HIPAA = 6 years)
  │
  ├── System audit shard (cluster-wide operational events)
  │   └── Contains: node events, maintenance, non-tenant-scoped events
  │   └── GC: configurable retention (default 1 year)
  │
  └── Export pipeline
      └── Tenant export: filtered stream to tenant VLAN
      └── System export: to cluster admin's SIEM
```

### GC interaction with delta GC (I-L4)

- Each tenant audit shard tracks its own watermark per data shard
- Delta GC checks the relevant tenant audit shard's watermark
- A stalled tenant audit shard blocks delta GC only for that tenant's
  data shards (not cluster-wide)

## Rationale

- Single global audit log is a cluster-wide GC bottleneck (B-ADV-1)
- Per-tenant sharding: stalled export for one tenant doesn't block others
- Audit retention aligns with compliance (HIPAA 6yr, GDPR varies)
- Archived events move to cold storage (bulk-nvme pool) after active retention

### GC safety valve and backpressure (analyst backpass contention 2)

**Default behavior (safety valve)**: if a tenant's audit export stalls
for > configurable threshold (default 24 hours), data shard GC proceeds
anyway. The audit gap is logged, and the compliance team is notified.
Storage exhaustion is worse than an auditable gap.

**Per-tenant configurable**: tenants can enable **audit backpressure** mode.
When enabled, if the audit export falls behind, write throughput for that
tenant is throttled (reducing GC pressure at the source). This preserves
audit completeness at the cost of write performance.

| Mode | GC behavior | Write impact | Use case |
|---|---|---|---|
| Safety valve (default) | GC proceeds after timeout | None | Most tenants |
| Backpressure (opt-in) | GC waits; writes throttled | Slower writes | Strict compliance |

## Consequences

- More audit shards to manage (one per tenant + one system)
- Audit Raft groups are lightweight (small append-only logs)
- Archival pipeline is a background process
- Safety valve prevents storage exhaustion from stalled audit export
- Backpressure mode available for tenants with strict audit requirements

---

## Amendment (2026-12-13) — An unregistered audit consumer must not read as "nothing to wait for"

§29's *"Delta GC checks the relevant tenant audit shard's watermark"*
holds only once that shard is **registered** as a consumer. It is not,
and the omission fails **open**.

Measured 2026-12-11/13:

- the GC boundary is `min()` over *registered* consumers —
  `kiseki-log/src/watermark.rs:54` `gc_boundary()`, consumed at
  `raft/state_machine.rs:798` and `store.rs:457`
- the only consumer registered in production is `HYDRATOR_CONSUMER`
  (`raft_shard_store.rs:1467`)
- `"audit"` appears as a watermark key **only** in a `#[cfg(test)]`
  fixture (`raft_shard_store.rs:2363`)

So delta GC today advances without consulting audit at all, and I-A4 is
unenforced.

The architectural reason is not an omission in §29 but a direction
mismatch: **`kiseki-audit` never reads the delta log.**
`AuditStore::append(event)` is a *push* API called by whatever performs
an auditable action, so nothing in audit is positioned to advance a
consumer watermark.

**Amendment**: `min()` over registered consumers already gives
fail-closed behaviour once `"audit"` is registered — a missing or stale
consumer holds the boundary down. What must be added is that an
**unregistered** audit consumer is a *refusal to GC*, not an absence of
constraint. Phase 19d appends `audit_consumer_is_registered` as a
separate predicate for this, rather than weakening the existing
`audit_consumer_allows_delta_gc` (per the plan's decision 2: no frozen
predicate is edited).

Granularity is unchanged — per-shard, as §29 already specifies.

*Origin: this was the one point in the withdrawn ADR-052 that ADR-009 did
not already decide. ADR-052 restated §§29-33 without citing them and was
deleted; see `specs/escalations/2026-12-13-adr-frugality-review.md`.
Implementation remains Phase 20c.*

## Note (D29d-a, 2026-12-19)

The "GC" lines in the layout above conflict with `specs/theorem.md` §4
(A) ("𝒜 is append-only") and I-A1, which govern. Read them as follows:
archival moves an audit record to another storage tier and deletes
nothing. An archived record stays in 𝒜, stays under (D), and stays in
the tenant export. No audit record is deleted at any age. "Retention"
here means how long a record stays in the active tier. The watermark
that gates data-shard GC (§"watermark") is the *capture* watermark
(I-A4), not export progress; see `specs/implementation/enforcement-parity.md`
D29d.

## Amendment (2026-12-20): one audit group, one logical stream per tenant

**Owner's decision**, settling `specs/implementation/enforcement-parity.md`
D29d (c): this ADR said per-tenant Raft groups, and the code has one
group.

**Decision:**
- Audit is **one physical Raft group** (the D29a group). Each tenant has a
  **logical stream** in it.
- The system shard of §Architecture becomes the stream of records with no
  tenant scope.

What each stream keeps of the per-tenant design:
- **Its own capture watermark per data shard** (§"GC interaction"). A
  tenant stream that falls behind blocks delta GC only for that tenant's
  data shards, while the group itself is healthy (see "Given up"). I-L4, I-A4 and I-A5 are unchanged.
- **Its own retention,** set by compliance tags. "Retention" means time in
  the active tier, as the D29d-a note above says: nothing is deleted
  from 𝒜.
- **Its own export:** a filtered stream (`include_in_tenant_export`, I-A2).
  It is delivered on the tenant management endpoint, a network plane
  separate from cluster management and from data (D38a, D38b). I-A2's
  "delivered on tenant VLAN" is satisfied by deploying that endpoint on
  the tenant's segment.

**Given up:**
- The scaling rationale ("a single global audit log is a cluster-wide GC
  bottleneck"): every audit record now passes through one group.
- **Physical GC isolation.** The per-stream watermark isolates a tenant
  stream that falls behind *logically*. But if the one group is
  unavailable or slow, capture stalls for every tenant at once. Under the
  2026-12-13 amendment that holds delta GC down cluster-wide, fail-closed.
  That is B-ADV-1's failure mode, accepted here. I-A5's safety valve still
  bounds it per tenant.

Throughput, or isolation beyond one group, is a future amendment, to be
revisited when measured.

---

## Amendment (2026-12-24) — What may be in a record's text (I-A3)

The mechanized I-A3 says that no audit artifact holds a tenant's plaintext,
and an object's name is plaintext (`theorem.md` D12). Until now nothing
checked that: the text was a string, and each emitter formatted its own.

Architect default:

- A record's actor and description are `kiseki_audit::AuditText`. It is put
  together from pieces with `audit_text!`. A piece is fixed wording, a number,
  an id, or a string under a label that says where it comes from: `Typed`
  (somebody typed it for the record, such as a reason; it is quoted), `Named`
  (a name of the control plane or the hardware), `Reported` (a component's
  error or refusal) and `Principal` (who called). A string without a label
  does not compile.
- The label is a statement by whoever writes the emitter, and the compiler
  cannot check it. `verification/audit-sources.py` lists every labelled source
  and fails when one is added, until it is accepted there. The question to
  answer is: can this hold an object's name, a path, an attribute or content?
- The log's format does not change: the text is stored and sent as a string.
- A bucket's name may be in a record. A bucket is a namespace, which is
  control-plane configuration. The plaintexts of D12 are chunks and delta
  payloads.

## Amendment (2026-12-28): records of data operations, and an age for every record

**Owner's decisions** of 2026-12-26, in `specs/implementation/enforcement-parity.md`; the
rest is an architect default and marked so. Spec: `specs/theorem.md` §4 (A) and §7 G48,
`I-A8`, `I-NG7`. §2 is built, with the reader and the gap of a node that is taken out, and so are the limits for data operations (§3), §4, §5, §7 for a tenant's records of data operations, and §8, the age of the other classes. The receiver for those, and the room of a stream (6), are not (issue #336).

This replaces the note D29d-a and the sentence of the amendment of 2026-12-20 above where
they say that nothing is ever deleted from 𝒜. What the note says about the capture watermark
stands.

**1. Two places for records.** A record of any class but the data plane's is an entry of the
audit group, as today. Records of data operations do not go there: the group keeps every
entry in memory and in each snapshot. A node writes them to a *spool* on its own disk. From
there they go into *segments*, one for each tenant that has any, each an object in a namespace
that belongs to the cluster (below), at the latest a sixth of `δ_A` after the oldest record in
them. Then the node tells the audit group, in one command for all of them, and the group takes
a file of the spool only if it follows the last one it took of that node. The group keeps for each
node up to when its records are complete, and for each node and tenant the list of segments, each
with its hash, its times, its size, and which records are in it. That list stays short because the
node merges segments: sixteen of one size become one of the next, up to what a tenant makes in half a day
or a million records. Without that a month of ten-second segments would be 260,000 entries for each node and tenant, in the
memory of every voter. A command replaces the sixteen by the one, or does nothing if
one of them is not there any more. A segment has one tenant's records and no more, so that what one tenant
keeps (a hold, a receiver that is away) keeps nothing of another's. For the same reason
records are numbered for each tenant: a number for all would tell each by its holes how
busy the others are. The numbers of a node go on over a restart, from a number that its clock
gives, or a higher one if the clock went back. (Architect default.)

Whether something is missing between two files is counted, and no clock has a say in it. A spool
has an id of its own, made with its directory, and each start of the node says which one was before it;
both are on the disk before anything else is written. A file is of one spool, one start, and has a number in it. The
group keeps for each spool the last file that it took, takes no file at or before it, and so takes none
twice when a loss of power brings back files that were removed. The next file is the next number of
the same start, or the first of the next start if the last one ended in order. Any other leaves a
gap: after a crash, on a disk that was replaced, and where a file could not be read. A file that
the disk cannot read, or that somebody removed, is set aside after five attempts, and those behind it go
on. An error that says nothing about the file, such as too many open files, gives nothing up: the file waits,
and those behind it. (Architect default.)

A data directory that was put back from a copy is not in the failure model: what the shards of
that node acknowledged since is gone from it. For the audit records it still must not end in silence. What the node writes
from then on is of a new start, so the group takes it, with a gap before it. A file of the copy that is
older than what the group has is set aside and not deleted: nobody can say whether the group has what is in
it. If the clock is behind the group's last file as well, that holds for all that this start of the node
writes, and the node says so in its log for each file. (Architect default.)

A file of the spool, and the small segments that were merged, are deleted only when the new
segment survives a loss of power. The node writes its own copies to its disk, and waits for twice the
time in which any node does that by itself. The others do not say when they have; a node on which that
fails for longer, together with a loss of power everywhere, could still lose a segment. The group's list then
names it, so an auditor sees that it is missing. That time is the longest of
`KISEKI_CHUNK_FLUSH_INTERVAL_MS`, `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS` and
`KISEKI_INTENT_FLUSH_INTERVAL_MS`, which have to be the same on all nodes. A node makes a file
every ten seconds, so with one of them at five seconds or more it cannot keep up. (Architect default.)

The namespace belongs to a tenant that is the cluster itself. Its id is reserved: no certificate
names it, a node takes it from no request, and its namespace can be made by the cluster only. No
list and no policy is asked about it: the servers may do everything there and nobody else
anything, whatever protocol they come by. Its keys are not shredded, also not as break-glass: under
them are the records of every tenant, in which who it was is sealed under the tenant's own key.
(Architect default.)

A node that stops waits at most 10 s for its clients. Then it lets no request begin any more, waits 2 s
for those that have, and says in its last file that nothing is missing. If one has not ended by then
it does not say so, and the next start leaves a gap. It has 5 s more to hand over what it has. So a supervisor
should give it 20 s. By then the node acknowledges no write of others any more, so the
last segments need enough of the other nodes; without them, and with flush intervals above two seconds, the last file is
handed over at the next start. A node that finds that it was evicted does the same before it ends, but for the 10 s,
and so does one whose listener ends with an error. One that fails while it starts, after it opened its spool,
leaves a gap although nothing was lost. (Architect default.)

**2. What is recorded.** Writes, deletes, renames, creates, changes of attributes and rights,
and refusals, always. Reads, listings and lookups where the tenant or the namespace has them
switched on, and always for a strict tenant (owner). Strict is a tenant in backpressure mode
or with a HIPAA tag (architect default). A segment is stored by column and compressed before
it is encrypted (owner: "compress this data by default"). The identity in a record is sealed under
the tenant's key (`I-Acc8`), and nothing else is: a record outlives a crypto-shred, and who it
was does not. Where there is no key to seal it with, the record says so in its place.

*The switches* (architect defaults, S3b). There are three for a tenant: record its reads,
record those in one namespace, and backpressure mode, in which nothing is done before it is recorded. Only
the tenant's own admin turns them. A cluster admin cannot, or they could read a tenant's data
and leave no record. A HIPAA tag is not a switch: it has reads recorded whatever the switches
say, but does not by itself put a tenant in backpressure mode, which may refuse its work. Each turn is a
policy change that is recorded before it is done (`I-A7`). The control plane keeps the switches, unsealed: they
say nothing about a person or a name. A node goes by its own copy, which is at most as old (a
minute) as the one it judges rights by. While it cannot tell how old its copy is, it records everything, and first. A server of one node has no control
plane and no switches.

*Who reads them* (architect defaults). Only the tenant's own admin, by a call of `ControlService` that any node answers. An
operator may not, and SRE may not: who does what inside a tenant is the tenant's. The answer goes node by node and says of
each how far it is complete, what is missing or was lost, and which segment cannot be read, in its place; a command that
met one of these ends with an error. The identity is opened with the tenant's key: after a crypto-shred it stays
sealed, and if the key cannot be had at the moment there is no answer, so that nobody takes "not now" for "never". The key is
asked for again for each part of the answer (`I-K15`). A node answers four tenants at a time, each once, and ends an answer of
which nobody takes anything for a minute. A record has the ids of buckets and objects,
not their names. That an admin reads the records is not itself recorded.

How it is recorded at an edge (architect defaults, S4):
- A protocol wraps what it does for a request once; the gateway below says which namespace and
  object it was. So one request is one record, however often the gateway is asked for it.
- The record says how it *was*, and not what the client is told: a thing that they may not know
  of is "not there" for them and "not permitted" in the record. To remove what is not there succeeds
  over S3, and is "not there" in the record.
- A change that ends with a server's error is recorded as *unknown*: the node may have given
  up waiting for something that still happens.
- A request that changed something and failed after that is recorded as *in part*, whatever the client was
  told: a SETATTR sets the size, then the rights, one after the other. The record does not say which of
  them were done, nor whether what failed then was for want of a right.
- A rename is about what gets the new name. That something else had that name, and is gone, is
  not in the record, as it is not for a write over a name.
- The bytes are those that came with the request or went out with the answer, also if it was refused.
- A request whose signature or key does not hold is nobody's, so no tenant has a record of it, unless it
  came with a tenant's certificate: then it is a refusal of that tenant's.
- A namespace with a HIPAA tag has its reads recorded, also if its tenant has none. What is about no one
  namespace, such as a list of the buckets, is recorded by the tenant's tag or switch alone.
- *S3:* each request about a bucket or an object. Not a login (`POST /`), which has a record of another class.
  A request that these records have no operation for is refused (501) before any handler has it.
- *Native API, and with it the FUSE mount:* each request, whichever binding it comes by. A stream is one. Nobody's
  is a request that cannot be read or names no tenant, and a stream that breaks off or sends its parts in another
  order asked for nothing yet. One that names its tenant and makes no sense is *invalid*. One whose certificate is another tenant's is a security
  failure and recorded as that. Leases have records of their own (`I-NG23`). Passes, keys and the
  topology are no data. A token that does not hold is "not permitted"; one that cannot be judged now, "unavailable".
- *NFS:* each procedure of NFSv3 and each operation in a COMPOUND that is about data, and each READ at a data
  server. A handle that the data server does not take (forged, withdrawn, too old, another tenant's) is a READ
  that was refused. A COMPOUND that is answered from its session's slot was recorded when it was carried out. No record
  has what is about the session, the connection or the mount alone, nor what gives something back
  (LOCKU, OPEN_DOWNGRADE, LAYOUTRETURN).
- What fits no name exactly: an open that may make the file is a *create*, any other a *look*; locks, layouts and
  CLOSE are a *look*; COMMIT and fsync are a *write* of no bytes; to set a mode, an owner, a group or an ACL is a
  change of *rights*, also if a size or a time is set with it.
- An edge keeps the sealed form of up to 65,536 identities in memory, with the identities, until the node stops. A
  crypto-shred does not clear that: nobody asks with that tenant's keys any more, and what is sealed cannot be opened.
- Who it was, beside the sealed identity: the name in the client's certificate; the tenant if it showed
  the tenant's; that it was a pass; or `unauthenticated` without TLS.
- An operation that has to be recorded first and cannot be is not carried out. The client is told to come
  again (503, `UNAVAILABLE`, JUKEBOX, DELAY). In a COMPOUND the operations before it have taken place.
- An unstable NFS write is *done* when the node has the bytes, as the client is told. If they are
  lost before they are stored, the client learns it at COMMIT, and that has a record.

**3. How long.** (owner; the lower bounds are an architect default)

| Records | Kept | Never less than | Setting |
|---|---|---|---|
| Data operations | 30 days or 1% of the node's capacity, whichever comes first | 1 day, and 0.1% | cluster; a node's own wins for the segments that it wrote |
| All others | 1 year, longer where a compliance tag says so (HIPAA: 6 years) | 90 days | cluster |

A shorter limit counts for records that are made after it was set. Otherwise whoever may set it
could remove the record of what they have just done, and of the change itself. Less capacity counts in the same
way: a node that starts without some of its disks keeps the records that it had room for. The first that it says counts for all of them, also for those from before: a limit that did not count for the oldest would keep the rest too, for only the oldest may leave. A node has of its own only the
limits that were set for it, and the cluster's for the rest. A limit for a node that the group has never heard of is refused.
(Architect defaults.)

A node's record time never goes back: after a restart it begins no earlier than what the group
last heard to be complete. Nor may it run ahead: the group takes no "complete up to" that is more
than 20 s ahead of its own clock, and the node then corrects its clock and stamps what it has not
handed over yet again, in the same order. Otherwise a node that once started with a wrong clock would
have records that cannot leave for years. Horizons are in that time.

No setting lets audit records take more than 10% of a disk. That is one ceiling for each
physical disk: where the system disk is a data device too, it is one and not two. It
counts bytes as they are on the disk, so each copy where it is: the spool, the segments, and
the group's records on a node that votes in it. What is *free* is the smaller of what the ceiling
leaves and what the disk really has. The admission of metadata (I-SF2) counts the spool.

**4. Room.** The room is the node's and shared by the tenants. (Architect default.)

- *Beyond the 1%:* the oldest data-plane records leave of the tenant that has the most there. What
  only a hold or an unconfirmed delivery keeps is not counted, for either: otherwise one tenant's hold
  would push the records of all others out.
- *Under the ceiling:* a tenant whose records may not leave gets a place for a new one as long as
  what it has there is less than what is free, of nine tenths of the ceiling. So one tenant
  alone takes less than half, and one that comes later less than half of the rest. That gets
  small when many receivers are away at once, so the last tenth is only for records that
  nothing keeps. A tenant that has no place stops there, and nobody with it.

*How the ceiling is kept* (architect defaults, 2026-12-29, rev 3 after two reviews, amended after the review of the code; built). Rev 1 computed from the list of
segments what the disks hold, and the two come apart: chunks that a retention hold keeps, disks of several kinds, a change
of the nodes or of the number of copies, a node that says a wrong size. So the disks are measured.

- *Measured.* Everything that is stored for the cluster's own tenant has a label in the node's chunk records, whole copies and
  fragments. Whoever stores or repairs one goes by its tenant, which the chunk's row says, and by no name in a request or a setting; so a rebuilt copy has the label too, and no
  tenant's chunk can get it. Every 30 s a node adds up what they take on each device, in allocated blocks, in the list or not: as long
  as the bytes are there they count. (What a version before this one stored has no label and is not counted. No such installation exists.) That over the size of the device is its *fill*, and the device with the highest one counts.
- *Which device.* Segments go to the tier that has the most room in all, and to the next if that is full: they are written once and
  seldom read. The 1% is of that tier too, and no longer of all devices: on a node with 2 TB of NVMe and 100 TB of disks they would take half of the NVMe.
- *Unequal nodes.* Every node gets the same part of all segments, whatever its size. So the 1% of a node is the 1% of the smallest one. When
  a smaller node comes, that counts for new records, like every lower limit. The leader tells each node what the smallest one has, once all have said
  what they have, and each brings that to the group as its own. Until all have, a node goes by what the group knows of it already. It says its
  own size only if that is less, or if the group knows none after a minute: a higher limit counts for old records too, and cannot be taken back.
- *Who hears of it.* A node tells the group's leader its fill and its size with each file it closes, every ten seconds, and gets the answer who has
  no place. The leader keeps the last word of each node in memory, for a minute. It is no command: nothing of it is in the group's log or
  state, and voters of two versions cannot come apart over it. A leader that has not yet heard from all nodes that are there says that it does not know, for
  a minute at most.
- *Who gets no place.* The highest fill counts, for all nodes, since each writes to the disks of all. From 9% on nobody gets one, until it
  is below 8.5%. Below that only a tenant that a hold or a receiver keeps can be without: if what it has is not less than what is free of 8%, where
  *free* is what the kept do not take. What others have that nothing keeps does not count against it, and neither do bytes that no list has.
- *The last 1%* is for what comes in between two measurements, for merges, and for a spool that is handed over after the group was away. It is not
  enough when a node is taken out of a small cluster that is at its limit: its copies go to the others, and from four nodes to three 9% become 12%. No setting
  does that, and nothing is deleted for it. New records stop, and the alert says so.
- *Nothing is removed for the ceiling.* The 1% and the 30 days remove, and nothing else. To delete the records of many because one disk is small is worse
  than a gap, and cannot be undone. A lower limit counts for new records only, so what helps at once is a larger disk. A new empty device among many gets most of the new segments, so it fills first. That is why the alert comes at half.
- *A node that says a wrong fill* stops the records of all. Accepted: nodes are not in the failure model as liars, and the number comes from the
  allocator. The alert names the node and the device.
- *The spool.* The node decides that itself, because it has to when the group is away. The spool may take a tenth of the system disk, less
  what the audit group's files take there, but at most half for them (their own bound is a later slice), and less the segments,
  if the data is in files on the same filesystem. It is a tenth of each filesystem, not of the disk: a partition for the data has a tenth of its own, and to take that
  off the spool's would leave a node without a spool. A filesystem is known by its device number. Subvolumes of btrfs and datasets of ZFS have one each and share their space: there the data belongs on another disk. A tenant gets no place if what it has in the spool
  is not less than what is free of nine tenths of that, or of what the file system really has. Files that were set aside, and those that
  an earlier start left, count as nobody's. So a crash gives a tenant a new half of what is left.
- *No answer.* After a minute without one a node goes by its spool alone: the records wait there (6).
- *Gaps.* A tenant without a place has a mark in the first frame of a file in which something is lost, and the number when the file is closed. That does not fill
  the disk, as a row in each frame would. If the node crashes in between, the mark says that records are missing up to the end of that file, and not how many.
  The marks are charged to nobody. While nobody has a place, and files wait for the group, no further one is begun: the open one tells the whole time, and grows by a
  few bytes in ten seconds. Without files that wait they
  are closed and handed over as ever, also empty, so the node does not count as away.
- *What it means.* A tenant without a place goes on working, and its records are a gap that its admin sees. One in backpressure mode is refused.
- *Metadata (I-SF2).* Its admission goes by what the file system of the data directory has in use, so it counts the spool already.
- *Small segments* are stored as chunks too, and never inline: inline they would be on the system disk of every node of their shard, where nothing measures them.
- *Not in slabs.* The compactor leaves the segments' namespace out: in a slab they could not be told apart.
- *A server of one node* removes nothing (5), so it stops recording at the ceiling, with the alert.
- *Nodes that were replaced and never evicted* still count for whose clock it is (5). If they are the most, nothing leaves any more. An alert says when the time of the log stands still.
- *Who sees it.* Gauges of the node: the fill, what the spool takes and may take, whether anybody has a place, and how many tenants have none. No
  tenant is named in them: `/metrics` asks nobody who they are.

*Segments and the holds on data* (architect default, built 2026-12-29; amends ADR-051's interim rule). While any retention
hold of ADR-010 exists no node frees a chunk that a hold may cover. Under a hold of six years no segment would ever free its bytes, and after some time nobody would have a place.
No hold covers a segment: one on the cluster's own tenant or namespace is refused. So for a chunk of which all rows are the cluster's own the fence counts no hold. Everything else
is as for any chunk: a node that is behind frees nothing, and no shard may have a live row. It goes by the tenant of the
chunk's rows and never by its label. The sweep knows the tenants of the rows that a chunk lost, not of one that it still has. That a tenant's
object is never the same chunk stands on the ids: the server derives them with a key of each tenant's own (`TenantIsolated`). The leader of the control plane refuses such a hold too if a node of
an older version forwards it. One that was there before is not kept.
A copy that was left behind without any row has no tenant to go by, so under a hold it stays, as it does for all.

**5. When a record goes.** It is past its limit, *and* the tenant's audit pipeline has
confirmed it, if there is one, *and* no hold covers the tenant. One command of the group moves
the horizon of the tenant, class and node, leaves the record of it, and takes the segments
off the list. From then on they are not in the log, and a hold that comes after it
does not cover them. The bytes are deleted after that. So a crash between the two leaves bytes
that nobody owes, and never a missing record that nobody explains. The horizon never passes what
the node has not handed over yet.

(Architect defaults:) the group's leader looks once a minute, proposes 64 removals at a time, in which every node has its turn, until there are no more, and
the group judges each again when it carries it out, so a hold that came first wins. Nothing leaves of a
node that is away: one that has handed over nothing complete within the last minute, until it has been
back for a minute. One that was taken out of the cluster owes nothing, and its segments age. A segment leaves as
a whole, when the limit of its first record is over, and two that share a millisecond leave together. A node tells the
group how large it is when it starts; until it has, there is no limit by size for it. Bytes
that could not be deleted are tried again until the leader changes; after that nobody asks for them.

*Whose clock.* (Architect default.) A removal is for good, so it goes by no one node's clock, nor by the leader's: "now" is
the time that more than half of the nodes have handed over to, of those that were not taken out. If most of them are away it stands
still, and nothing more leaves. Where there are not two nodes nobody can tell whether the clock is right, so nothing leaves: a server
of one node keeps its records, and has no holds or limits either, for want of a control plane. A node that was cut off
and goes on working is away until a minute after it has come up with the others, also if it does so in small steps.

A *hold on audit records* is its own thing, and not a retention hold of ADR-010, which is on a
namespace's data and which every HIPAA namespace has for six years. A tenant's admin sets it, or a
cluster admin. It covers what is there at that moment and what comes, and the answer says from
when on. It wins over the limits and not over the ceiling of 10%. (Architect default.) The tenant's
hold and the cluster's are two: each admin lifts their own only, because it may be about the other, and records stay
until both are lifted. The leader of the group says when a limit or a hold began, whatever the
asking node says. Limits are for a cluster admin alone. Any node can bring these commands to the group, as it can bring a
tenant's question; that an admin asked is checked, and recorded, at the control plane's leader.

**6. A record that has no place to go.**

- *The receiver is away:* records stay beyond their limit, up to the tenant's room (4).
- *The node cannot reach the audit group:* they stay in its spool, up to the same. A metric says so for
  as long as it lasts: `kiseki_audit_records_taken_timestamp_seconds` is when the group last took a file of this
  node, which is every ten seconds also if nothing happened. `kiseki_audit_operations_refused_total` counts the
  operations that were refused because there could be no record of them.
- *The tenant has no room left:* its operations go on, and the interval is recorded as a gap of
  this tenant.
- *A tenant in backpressure mode:* before an operation is judged or has any effect, a record that
  it was taken on goes to the audit group itself, which keeps it until a segment has it. No object
  is written for it, and operations that wait at the same time share one command. Then the
  operation is carried out, and how it ended is a second record, which goes the way of all others
  and names the first. If the first cannot get there, the operation is refused, and there is one
  answer for that whatever the rights are. If the second is lost, the first says that the end is
  not known. So the tenant waits once for each operation. The group takes 64 MiB of such records at a
  time, and of one tenant as long as it has less than what is free of that; beyond it the operation
  is refused. All tenants of one node together leave a quarter to the other nodes, because a node can name any tenant. Without that bound a cluster that cannot store segments would fill the memory of the group.
- *A record of another class has no place.* The rule under (4) holds in the group too: a tenant whose
  receiver has been away, or whose hold has lasted, for so long that it has no place there has its
  own acts refused, as when the audit group cannot be reached, and no other tenant's. An alert comes at half
  of that. A tenth of the group's room is kept for what must always be possible, or
  what nobody asked for: to lift a hold, to change or remove a pipeline, the record of a removal, to
  take a node out, a crypto-shred, a device or a node that fails. A denial by a policy that cannot be recorded is
  answered as unavailable, before the policy is judged. There is no gap for these classes.

**7. The pipeline.** The "export pipeline" of the layout above: one receiver for each tenant,
and one for the system's records. What it may have missed is sent again. A pipeline that is set up later gets what is
there at that time.

(Architect defaults, 2026-12-29, for a tenant's records of data operations; §8 has that of a tenant's
other events; the system's own pipeline is not built.)

- *The receiver fetches.* No node connects to an address that a tenant gave: it would let a tenant make the servers speak
  to anything that they can reach, and need the tenant's secrets on every node. The old service for it had no place for
  what a record of an operation says; nobody served it, and it is removed (2027-01-02).
- *Who it is.* Whoever holds the tenant's certificate for it, with `OU=audit-receiver` (`I-Auth6`; the owner's decision, 2027-01-01, G75). It
  can fetch, confirm, and see how far the pipeline is, and nothing else: no data, no giving up of a segment, no switch. It has a name, by which the
  pipeline says who confirmed last. A certificate that has the OU of an admin too is neither. One whose OU is written in other letters, or cannot be read, has no rights at
  all, and not those of a workload. The tenant's admin can do the same, so a receiver from before goes on.
  A server from before takes the new certificate for that of a workload, with access to data as far as rights allow, so none is issued before all servers are upgraded.
  A tenant has one receiver: two would share one place in the log, and what one confirms the other may never get.
- *When the tenant is gone* (the owner's decision, 2027-01-01, G75). No cluster admin can turn a tenant's pipeline off (`I-T4`), with one exception: once the tenant is gone. It is
  if its key is destroyed, and (architect default) nothing was confirmed in the last 7 days, because two cluster admins can destroy the key of a tenant that is there and says nothing (`I-K22`), and
  a tenant that destroyed it itself may still fetch its last records. The server asks the keyservers and not its own copy, and refuses if none answers. It asks only if there is a pipeline, because
  to ask for the key of a tenant that never had one makes one. A tenant with a pipeline that has stored nothing yet gets a key so, as it does when its receiver asks; it can then not choose a key of its own any more.
  Nobody but the tenant's admin turns a pipeline on. The act is on record before it happens, in the tenant's stream, with
  the name of the cluster admin. The answer says that it is off and no more, and a refusal not whether there is a pipeline.
  What had waited for the receiver is then like other records: it counts towards the room, and what is past its time, or has no room, leaves within minutes. A hold keeps it, and HIPAA's six years for the events of (8) stay.
  A server from before does not know that a tenant can be named here, and takes the own one: another reason to upgrade all first.
- *On and off* are policy changes, on record before they happen. Off and on again is another pipeline, with the next
  number, and begins from the beginning. A confirmation names the number, and so do the commands that turn it and that give a segment up, so
  one from before does not count.
- *What is confirmed* is, for one node, everything that ended before a time, and not a record's number: the numbers of a
  node begin anew when it lost its disk. The state is in the ledger of the audit group, where a removal is judged too. A
  confirmation holds if it is of this pipeline, does not go past what the node has handed over completely, and
  nothing came late from the node since the answer began. If something does come late, which only a node that
  had been taken out can cause, the confirmed time goes back to where that begins.
- *The answer* gives a node's segments by time, and says after each part, of 1000 records at most, up to when the receiver
  now has everything. It ends, in order, after 64 segments, 8 of one node, or two minutes, also in the middle of a segment, and says if
  there is more. Every other time the node that is furthest behind comes first, and else any: one whose segments take minutes and
  are not read in the end would be first for good. A node answers two receivers at a time, beside four admins who read. One that had its turn
  within the last minute lets those go first who were refused in the last three. The record that an operation was begun (6) is sent only with its segment.
- *Something cannot be read:* the answer has nothing more of that node, and nothing past it is confirmed. So it
  waits until it can be read, or until the tenant's admin gives up that one segment by its id (G54). That is on record before it happens, the
  answer has a note in the place of the records if they still cannot be read, the
  segment stays in the log for as long as any other, and a pipeline that is turned on anew asks for it again. A receiver
  never does this by itself. A record whose identity can never be opened again, after a crypto-shred, is no such case.
- *What waits* is kept as what a hold keeps (4): it does not count towards the limit by size, and is bounded by the
  tenant's room. A gauge of the group's leader has the age of the oldest.
- *A receiver may get a record twice.* It tells by node, number and time. A gap it tells by node, beginning and
  kind, and the last word about it replaces the earlier ones, because a gap can grow. Where it begins does not change.
- *Files do not share a millisecond.* A file is complete up to a millisecond after its last record, so there is always a border
  between two segments that a time can name.
- *Versions.* A member of the group that does not know these commands cannot follow the log beyond one, and drops
  the state from a snapshot. So all nodes are stopped, upgraded and started. This is an exception to what ADR-004 says of
  two versions side by side. Once a pipeline has been on there is no way back to an older version, which would delete
  what was never confirmed.

**8. The other classes.** (Architect defaults, 2026-12-29, rev 2 after a review; built.) The records that the audit group keeps itself: keys, logins, admin
actions, policy changes, workflows. They are in one stream for each tenant and one for the system, in the memory of every voter, and
until now nothing ever took one out.

- *How old a record is.* Its own time is the clock of one node, which may be wrong, and it may have waited at that node for days. The group's time
  (5) stands still while half of the nodes are away. So the group sets a *mark*: when the leader's clock and the time that most
  nodes have reached are within a minute, and the last mark is a day old or more. That is judged when the command is carried out, and so is the last number of each stream that
  has something new. The time of the mark is the later of the two, plus a minute: no record before it is of a later time. It is above that of the last mark.
  A record's age counts from the first mark after it, so doubt keeps it longer, by a day or by as long as the doubt lasts.
  A leader whose clock is behind takes no file that is ahead of it, so the group's time would follow that clock and agree with it. So the leader proposes a mark
  only if it took a file from more than half of the nodes in the last two minutes and refused none of theirs for being ahead.
- *The time shown* is that of the node where the event was, which can be wrong. An event of a node whose clock was ahead can be shown with a time after the horizon
  and have left with those before it. The numbers of a stream have no holes, so what is missing at its front can be seen.
- *Horizon.* One for each stream (G55): the time of the last mark whose records have left. Records leave from the front of the stream only,
  all of one mark at once, by a command of the group that is judged when it is carried out. `record_may_leave` and `retention_has_ended` decide as in (5), and
  `horizon_moves` gets the time of the last mark for what has been handed over, and 0 for the absence of a node, which these classes do not have. A stream that is empty stays, with its last number and its horizon.
- *How long.* One setting of the cluster: 1 year, and never less than 90 days or more than 10 years (3653 days), since a longer one could not be taken back for what is there. A lower one counts for records that are taken after it, by their order in the log and by no clock: a mark
  has the highest limit that was in force since the one before it. A higher one counts for all that is there.
- *Compliance.* 6 years (2192 days), or the setting if that is longer, for a tenant that has the HIPAA tag, or has a namespace with it. The group does not know tags. Every minute the
  group's leader looks at its own copy of the control plane, not older than what rights are judged by, and tells the group which tenants it finds; the group keeps that
  and never forgets it: that a tag was taken away, or a namespace deleted, does not shorten what was promised for its records. Without a recent copy it proposes no removal.
  A tag that comes within the minute before old records leave is too late for them. For records that are made after it, it never is.
- *The system's stream* is of no tenant, and its records may matter to any (I-A2). It is kept as long as the longest of the tenants'. Nothing of it leaves
  while anybody has a hold on audit records. So one tenant can keep it for ever. Accepted: it is small, and a cluster admin sees why it stays.
- *A hold* on a tenant's audit records (5) covers these too. Whoever sets one, or a pipeline, is told the later of the two horizons.
- *A pipeline.* While a tenant has one, nothing of its stream leaves until the receiver has it. How it gets them is below.
- *What the log says.* Whoever reads a stream is told up to when its records have left, with every answer, also with an empty one, and both are read at one moment.
- *When nothing leaves.* The leader has gauges of when the last mark was set and of since when the oldest record is past its limit, and warns if there was no mark for two days, with the reason.
- *Versions.* As in (7): all nodes are stopped, upgraded and started. An older version drops the marks, the limit and to whom HIPAA applies. After a way back
  and another upgrade the events age anew, but a tag that is gone by then, and a longer limit, are forgotten.
- *A server of one node* has no marks, for the reason in (5), and keeps all.
- *Not built:* a pipeline for the system's stream, and the room of a stream (6).

*The receiver of the other classes* (architect defaults, 2026-12-29, rev 2 after a review; built).

- *One pipeline.* A tenant has one receiver, one switch and one pipeline number for all its records (7). A receiver that takes events says so when it asks; one that does not gets none, and an answer
  as before. An answer begins with the events of the tenant's own stream, from the first that is not confirmed on, by their number; then come the nodes. The events
  have a time of their own, 30 s before the two minutes of the nodes, and there are 10,000 in an answer at most, so they never keep the records of operations back. A part has 1000 events or 1 MiB, but always one.
  The leader of the group gives them.
- *An event* has its number, the wall time at which it happened, its type, who did it and the text, as they are stored: an identity that is sealed in a text stays sealed. A tenant is not told which node brought it (D39d).
  No key is needed for that, so events come also while the keys are away. The number of a node can be in who did it or in the text, as it is with the records of operations; an address never is:
  of an error that can be that of a connection or of a Raft group a record says the kind alone, and the server's log has the rest.
- *Head.* Before the events the answer says up to when events have left the stream, the number that the receiver had confirmed, and the first that is still there, or the next one if there is none. So a receiver that
  is set up late knows what it will never get. If a number is missing in the middle of an answer, the receiver had confirmed that event a moment ago, and it has left since.
- *What is confirmed* is a number of the stream: the receiver has every event up to it. It holds if it is of this pipeline and the stream has got that far; a lower one changes nothing. The numbers of a stream never begin anew, and nothing
  comes in before one that is there, so there is nothing "late" and nothing goes back. A pipeline that is turned on anew has confirmed nothing. Events and nodes are confirmed by one command.
- *Removal.* The events up to a mark may leave when the last of them is confirmed, beside everything else that §8 asks for. That goes into `record_may_leave` where a receiver's word goes for a segment.
- *Nothing is given up.* The events are in the memory of the group, so they can always be read.
- *What waits* is shown with the segments, and by the gauge: since the first mark after the first event that is not confirmed. Who looks at the pipeline sees the number that is confirmed and the last of the stream.
- *The system's stream* waits for no tenant's receiver, since none ever gets it: what concerns a tenant carries its id (G40c). There are exceptions, a retention hold on a namespace that the node does not know, and those stay with the system's.
  A hold of any tenant still keeps it. A pipeline of its own, for a cluster admin, comes later, and will have a place of its own in the state and not that of a tenant with a reserved id.

**Consequences**
- An auditor who asks for a time before the horizon is told that the records were removed, and
  up to when. They are never told that nothing happened.
- "Archived to cold storage" in the layout above has no meaning of its own any more: a record
  is in the log, or in a segment, or gone.
- A node that dies for good takes with it what is in its spool. When it is taken out of the
  cluster the group writes that as a gap, from where the node's records were complete, and
  the node's segments go on to age like any other. For a tenant in backpressure mode only the ends of
  its last operations are lost, never that they were begun. (Architect defaults:) the leader of the group
  does it a minute after it sees that the node was taken out, so that a node that stops in order has handed over
  by then and leaves no gap. If its orderly end was before it was taken out, there is a gap all the same: it may have been
  started again since. "Then" has a tolerance of 30 s, for what the leader sees late and for clocks: of a node that stops in order, is started
  again and dies, all within the 30 s before it is taken out, the last ten seconds can be missing without a gap. A node of which the group never heard has a gap from the beginning of time. A node that comes back
  after that can still hand over what it has; the gap stays, and that a request was begun may be there twice, with one number.
- A tenant can see from its own horizon that it had more records on a node than there was room for.
  It cannot see how much the others have there. Accepted: the limit has to be told.
- Many tenants on a node make many small segments. The command and the cursors grow with nodes
  times tenants that have records, and with the logarithm of the time.

## Amendment (2026-12-29): nothing waits for an export, so there is no valve

The decision above lets the GC of a data shard wait 24 hours for a tenant's audit export and then go on. No GC waits: no record is made
from a delta. What must be on record first is (ADR-057 R1); a data operation is recorded by the node that served it, or a gap record says that it is missing. What a stalled receiver has not got is kept by the rules of the amendment of
2026-12-28 (6) and (8). `I-A5` says so now (theorem gap G58). Backpressure mode is unchanged. The two proven functions of the wait and of the valve are gone, with
what they claimed; the note of 2026-12-13 above names one of them, and is history.

## Amendment (2027-01-02): the audit group is on its voters only

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 6 to 8 of `specs/implementation/phase-32-order.md`). Until then: every node is a voter of the audit group and has all of its records.

- **At most seven nodes vote,** as in the control plane (ADR-035, amendment of the same day), and the others have no copy. In a cluster of a hundred nodes 99 copies of every record are of no use.
- **A node without the group** hands its records to the leader, as every node but the leader does today. What it reads from its own copy it asks of a voter. It never says "no records" because it has no copy.
- **Whom a record is believed from** is decided by the list of nodes, and no longer by who votes (ADR-025).
- **The segments** of data-plane records are objects of the cluster's own namespace, whose shard has three members like any other (ADR-026).
