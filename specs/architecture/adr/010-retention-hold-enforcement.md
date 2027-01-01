# ADR-010: Retention Hold Enforcement Before Crypto-Shred

**Status**: Accepted
**Date**: 2026-04-17
**Context**: B-ADV-4 (retention hold ordering race)

## Decision

Compliance tags that imply retention requirements **automatically create
retention holds** when data is written. Crypto-shred checks for active
holds before proceeding.

### Mechanism

1. When a namespace has compliance tags (HIPAA, GDPR, etc.), the control
   plane derives retention requirements from the tag.
2. A **default retention hold** is automatically created for the namespace
   with the TTL mandated by the compliance regime.
3. Crypto-shred for a tenant checks all namespaces for active holds:
   - If holds exist: crypto-shred proceeds (KEK destroyed, data unreadable)
     but physical GC is blocked (correct behavior).
   - If no holds exist AND compliance tags imply retention: crypto-shred
     is **blocked** with an error requiring explicit override.
4. Override requires `force_without_hold_check: true` + audit log entry
   documenting the override and the reason.

### Compliance tag → retention mapping (configurable)

| Tag | Default retention | Source |
|---|---|---|
| HIPAA | 6 years | 45 CFR §164.530(j) |
| GDPR | Per DPA agreement | No fixed minimum |
| revFADP | Per data controller policy | Swiss FDPA Art. 6 |

## Consequences

- Retention holds are created automatically, reducing risk of human error
- Crypto-shred with override is audited (compliance team can review)
- Tenant admin can extend holds but not shorten below compliance minimum

## Amendment (2026-12-29): how the check is made

§3 and §4 of the mechanism are built; §2, the hold that a tag makes by itself, came with the amendment of 2027-01-01.

- **Who asks.** The keyserver destroys the keys, so it asks, when the shred is about to run: for the
  tenant's own shred and for a break-glass one. It asks the storage cluster (ADR-025, amendment of
  the same day) and takes no answer for a refusal. It takes the first usable answer of any
  node. That a node runs on its own, or that the cluster has no namespace of the tenant, is not
  usable: a node with an empty disk and no peers, and another cluster, say the same. Where the
  keyserver knows of one node only, that node may be on its own.
- **What is checked.** Each namespace by itself: it has to be retained if its own tags or its
  tenant's say so, and is held by a hold on it or on the tenant. One that has to be retained and is
  not held stops the shred of the tenant, whatever holds the others have.
- **The override** (`force_without_hold_check`) takes a reason, and both are in the record that is
  made before the keys are destroyed. A break-glass request may be run for 30 days after its
  window, so an override that was agreed to is not one for later data. For a break-glass shred it is part of the proposal, and an
  approval or acknowledgement that does not name it is refused: nobody agrees to it unknowingly,
  and nobody can add it when the shred runs. That a break-glass shred is due does not imply it.
- **Under GDPR and revFADP** a tenant needs a hold that is set by hand, or the override. Under HIPAA the tag makes one (§2, below).
- A hold that is released, or a tag that is given, after the answer is not seen. The shred is
  proposed to the key group right after it. If the group has no quorum then, it can commit later.
- `ProposeTenantShred` asks too, and says if the shred would be refused as things are.

## Amendment (2027-01-01, rev 2): the hold that a tag makes (§2)

The owner decided to have it built (D26a-vi). What §2 leaves open is an architect default here. Rev 2 is what a review of the design changed.

**T1. What is held, and for how long.** Where HIPAA applies, by the namespace's own tag or by its
tenant's, the data of an object stays for six years after the tenant ended the object: deleted it, wrote
over it, or renamed another one over it. Six years are the 2192 days of the audit log (`I-A8`). Not from the creation of the
namespace, as a literal reading of §2 has it: such a hold would end while most data is younger. Data that is not ended
needs no hold, as its references keep it (`I-C2`). Each version of a file that is written over is such an object, as with versions and retention elsewhere.

GDPR and revFADP name no time (the table above), so these tags make no hold, and a shred needs one that is set by hand, or the override, as before. That is so
for a namespace to which HIPAA applies as well: HIPAA's hold answers for HIPAA only. A tag of the tenant's own says nothing about retention.

**T2. It is not a record in the control plane.** It follows from the tag each time it is asked. So nobody can release it, which is
what "not shorten below compliance minimum" asks for, and no command is added. A hold that is set by hand extends it, as it does any other data's.

**T3. Not through the reclaim fence.** ADR-051 rev 2 has a node free nothing at all while there is any hold.
For holds that are rare and set by hand that is acceptable. One bucket with a tag would stop it for every
tenant, for good. So the reference stays instead, and `I-C2` keeps the data, large and small, in its namespace only (`I-C2b`, G74). The
fence and holds set by hand stay as they are. What never was an object's data is not covered: parts of an upload that was never completed, a write
that was refused, directories, symbolic links, and the empty first version of a file.

- What is written over has been kept as a marked row since ADR-040 rev 14, until the sweep of the shard's leader removes it.
  In such a namespace the sweep waits for the six years.
- A delete by a client removes the row today. In such a namespace its entry says that the row stays: every node takes
  the name away and marks the row as replaced by itself, which already means "it lost its name, and nothing has it". No reference is
  given up. To everybody but the tenant's admin the object is gone, as today. If the row is marked already, the entry changes nothing.
- The admin sees such an object in the list of those without a name, and can store its content under a name again. Its removal is refused: it says until when it is kept.
- An object that never had a name has not ended. If its admin removes it, it is over from then on and stays like the others, and the answer says until when.

**T4. The entry.** It is a named change that removes, with a note of a new kind behind it; for a delete by id it says the id. Whoever sends it asks the control plane
after the floor that each delete waits for (`I-V5`), so it knows each tag that was acknowledged before. A namespace that it does not know counts as one with the tag.

All nodes of a cluster have to have this version, as for the format of the rows (T5). A node of an earlier one does not know the note, and waits at that entry (`I-CP6`) instead of deciding
otherwise than the others; but what is deleted through it is not kept. An upgrade of one node after the other from a version before this one is not possible anyway.

**T5. Since when.** The row says it: `ended_ms`, beside the mark. Record version 8, store layout 9. For what was written over it is the time of the write that did it, for
a delete or a rename that of its entry, and never before the row's own. Both come from the gateway. So all nodes have the same time, also after a split, a merge, a
base, or on a new disk.

The gateway's own clock could be years behind, and then the six years would be over too early. So it takes the time in the middle of those that the nodes tell each other
(`I-T6`), its own included, and the later one of two. If that is within a second of its own clock, its own is good enough; never does it count from behind what the shards have
settled (ADR-047 R3-4). A node that has heard no other node in the last minute refuses to end anything that has to stay. The nodes that are asked are the voters of the control
plane; the only voter has its own clock and nothing else.

The leader removes a row when six years have gone by. It asks the control plane first, with a read index, whether the tag is there; without an answer it removes nothing. Its clock could have leapt, so it removes
such a row only while its clock agrees with those of more than half of the other voters of the control plane (`I-T6`; an answer of each in the last minute).

**T6. What it costs.** The space is not given back for six years, each version of a file that is written over included: a program that
stores a large file again every minute leaves a version each time. Under a quota each counts with its full length (ADR-025, Q3), and nobody can remove it before its time; a higher
limit is the only way. So such a tag belongs on a bucket of documents and not on a scratch directory, and the docs say so.
Kept rows count as rows when a shard is to split by itself (ADR-033 §3b), as they are in its store like the others.
The sweep must not read kept rows each minute: once seen they go from its index into one of their own, by time, in which the first ones are due first.

**T7. A shred.** With the tag a hold is active, so a shred of a tenant to which only HIPAA applies goes ahead without an override, as §3 has it: the data
becomes unreadable and its bytes stay. The record of the shred says that a tag's hold answered. Nothing is removed any more then, also not after the time is over, as
for all data of a tenant whose key is gone: its log takes no entry. Such rows are not failures of the sweep.

**T8. What can end it.** Nothing but time. The tags of a tenant only ever get more (`RecordTenantTags` adds), those of a namespace are set when it is made, and a
namespace cannot be removed. Whoever builds one of these has to say what becomes of what is kept. What was ended before the tag
came and has left already is not kept. A namespace that keeps versions keeps them for good, tag or not.

A hint that such an object may go early is refused, as under any hold (`I-WA14`).

**Not built:** to read or name again what is kept and larger than 256 MiB (ADR-059 D1 has that limit for every object without a name).
The list of objects without a name reads all rows of the bucket for each part that it gives, which takes longer the more is kept.
