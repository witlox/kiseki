# ADR-050: Device lifecycle state + chunk accounting for safe removal (I-D5)

**Status**: Accepted (2026-12-15) at rev 2; rev 3 (2026-12-29) says what a device is and how it is emptied, after Gate 1, and is built — adopts I-D2's lifecycle; open
questions 1–3 answered (see "Rev 2" below). It is the construction for
Confirmed `I-D5`, which has none otherwise. Adversary gate-1 on the rev-2 changes is still required before they are implemented; acceptance settles the design, not its enforcement.
**Date**: 2026-12-11.
**Deciders**: Architect. Adversarial review required before implementation.
**Context**: ADR-024 (device management + capacity thresholds), ADR-048
(slab-EC compactor), ADR-049 (cluster-side device inventory — this ADR extends
its record rather than adding a parallel one), I-D1..I-D5 (device invariants),
I-C3/I-C4 (fragment placement). Raised by the 2026-12-11 boundary audit:
`specs/escalations/2026-12-11-proven-rules-not-enforced.md` finding B1.

---

## Rev 2 (2026-12-15) — I-D2's lifecycle governs

The naming conflict recorded under Decision §1 is resolved by layer
precedence: `I-D2` is **Confirmed** and this ADR is Proposed, so the
device lifecycle is `Healthy → Degraded → Evacuating → Failed → Removed`.

**This is not a pure rename.** `Active → Healthy` is. `Draining →
Degraded` is not: `Degraded` (partial device failure, SMART warnings) is
a health observation, `Draining` an administrative intent. Under `I-D2`
the administrative removal path is `Evacuating`, which `I-D3` already
makes background and admin-cancellable. So the implementation enum loses
`Draining` (its role moves to `Evacuating`) and gains `Degraded`. That
enum change is an implementation follow-up; this ADR now specifies
against `I-D2`.

Do not confuse the device lifecycle with the **node** lifecycle of
`I-N1`, which does have `Draining`.

**Open questions, answered.**

1. The counter is **`fragment_count`** — fragments on this device, not
   chunks referencing it. EC places one chunk's fragments on several
   devices, so a chunk count would be wrong. Where this ADR's body says
   `chunk_count`, read `fragment_count`; the kernel's `chunk_count`
   argument is fed from it.
2. Lifecycle state lives in **control-plane Raft**. It is cluster-wide
   administrative intent; under `specs/theorem.md` its transitions must
   be audited (`I-D2`, clause (A)) and must survive node loss (clause
   (D)). Gossip satisfies neither.
3. **`Removed` is terminal.** A device brought back is enrolled as a new
   device with a new identity, so the audit trail of the old one stays
   unambiguous.

## Rev 3 (2026-12-29): what a device is, and how it is emptied

Architect. The owner asked for every proven rule to act in the running system
(`enforcement-parity.md`, Phase 30). Where this section and
the ones below differ, this one holds.

**What was missing.** ADR-049's `DeviceEntry` is a mount, which may span several disks, and a
pool's `PoolDevice` is a label that nothing connects to a disk. Neither can be unplugged. The store has
had what can since GH #115: a member of the node's `DevicePool`, a raw device or a `data.dev` file,
with a UUID in its superblock and a place in the store's address space.

**D1. A device is a member of the node's `DevicePool`, and its id is that UUID.** `ListDevices` and
`GetDevice` show the members of the node that is asked, each with the node, the path as configured, the path
it resolves to, the serial or WWN if the system knows one, medium, capacity, use and state. A node that does
not have the device answers `NOT_FOUND`. The labels in `pools.json` are read and ignored by the persistent
store. `AddDevice` is refused (`UNIMPLEMENTED`) there: a node gets its devices by `KISEKI_RAW_DEVICES` when it
starts, and a call that adds a label would say something untrue.

**D2. The state is stored with the list of places in the node's own store.** This replaces answer 2 of
rev 2 (control-plane Raft), for a clear reason. A node has to know at its start, before it reaches
the control plane and before it stores one byte, that it may put nothing on a device. If there were
two copies, one could say `Removed` while the other allocates. Each change that an operator or the worker
makes is in the replicated audit log before it happens (`I-D2`, clause (A)); without the audit log
`Evacuating → Removed` waits. What is lost: a view of all nodes' devices in one answer, an answer about a
node that is down, and a source for the node state `Degraded` of ADR-035.

*Format:* while every device is `Healthy` the list is written as before. The first other state writes a
longer entry, which an older version refuses to open. That is wanted: it would allocate on the device.

**D3. The states** are those of the kernel `device_transition_valid`, and the store asks it for every
change it stores. Stored are `Healthy`, `Evacuating` and `Removed`.
- `EvacuateDevice`: `Healthy → Evacuating`, also over a restart. Nothing is allocated on it from then on.
- `CancelEvacuation`: `Evacuating → Healthy`. What was moved stays where it is. The evacuation's id is the
  device's id, so it can be cancelled after a restart. Allocation resumes after the barrier of D4.
- `Evacuating → Removed`, by the worker, as D5 says. Final: a cancel that comes later is refused.
- **`Failed` is not stored.** It is what is shown for a `Healthy` device that is not there, and it is
  `Healthy` again when the device is (`I-C8`): a typing error in `KISEKI_RAW_DEVICES` must not cost a disk.
  That a device is missing, and that it is back, goes to the audit log as soon as the node can reach it (`I-D2`).
- A device with the id of a `Removed` one is not used, and the log says how to make a new device of it. If
  records name it, the node does not start.
- `Warning` and `Degraded` have no producer: nothing reads SMART values yet. `I-D3`, the evacuation that
  starts by itself, stays unbuilt.

**D4. What is on a device is counted from the records.** Counted are the extents of all records of the store:
of chunks, of fragments, and of those that are not served because another of their devices is gone.
Alternative A below was refused because a fragment could be placed during the scan. That cannot happen here:
1. the state is stored, and allocation on the device stops;
2. the store's exclusive lock is taken once and given back. Every write has the shared lock from before it
   allocates until its record is in memory, so all that had an extent on the device have their record now;
3. counting begins. The number only falls.

The scan goes over the records in parts, so that reads do not wait for it.

**D5. The move.** One worker per node, which starts again with the node for each `Evacuating` device. For a
batch of records:
1. read the extents, and check the bytes against the length that the record says and the
   checksum that the device keeps with them. A record has no checksum of its own, so the bytes of another
   write of the same length would pass;
2. write them to extents on other devices, of the tier of the record's pool;
3. sync those devices. If any sync of such a device failed since step 2, whoever asked for it, the batch is
   copied again;
4. for each record, under the store's shared lock and the chunk's own lock: look again. Only if the record
   is there and still names the extents that were copied, change these in it, with the count and the holds that it
   has now, store it, change it in memory, and release the old space. Otherwise free the copy.

No lock is held while a device works, during a sync, or while the rate limit waits. `throughput_mb_s` limits
the rate, and 0 means the cluster's `rebalance_rate_mb_s`.

*When it is empty.* `Removed` is stored only after: the count is 0; then one successful sync of every
device that stays, and after it of the record store; the count is 0 again; the audit record. The state is stored in
the same database, synced. If a sync fails the device stays `Evacuating`. Without this a power loss brings back
the records that name the old disk, after the operator was told that it is empty.

*Another evacuation.* A pass counts for the evacuation that it began in. If the device was cancelled and is
evacuated again in the meantime, the pass starts afresh: first the writers that chose the device while it took
data are waited for.

*A device that is failing.* The pool can sync chosen members. When a device becomes `Evacuating` it is synced
once more, and is then no part of the pool's sync, as long as it stays `Evacuating`: a disk that no longer takes writes must not make every flush
of the node fail. *(A disk that fails before it is evacuated has that effect today.)*

*Bytes that cannot be read* or are not those of the record: the node says from then on that it does not have
that copy or fragment, as of a device that is gone. The scrub stores it again from other nodes, which lowers
the count. Each pass of the worker reads it again; what can be read by then is moved and served. What a cancel
does with it is in D7.

**D6. What is refused.** Room is what is free on the `Healthy` devices of the same tier that are there, less a
twentieth of what these can hold, which stays free. A device that is gone has no tier that anybody knows, and
then the devices of every tier count. `EvacuateDevice` is refused if that is less than what is on
the device, or if no other such device is left; the answer says to drain the node instead (ADR-035). One
evacuation runs per node, and another is refused meanwhile. If moving the audit segments would push records of
operations over the ceiling (`I-A8`), it is refused, and the answer says so. `RemoveDevice` asks `can_remove_device_state`
with the state and the count of D4. Its refusal names which of the two is wrong. A node that starts without a
`Healthy` device says so as an error.

**D7. A device that is gone** can be evacuated: there is nothing to read, and the rest is as for bytes that cannot
be read. While the count is above 0 the answer says how many copies and fragments wait for repair, of how
many no node that answers has the chunk, and how many only a retention hold keeps. The node asks for that
as the reclaim of unused chunks does: it catches up with every shard, and then reads their rows. Without a
shard, or if one cannot be caught up with, or if the control plane may have made one that this node does not
have, nothing is dropped.
- *All pieces are where the rows of the chunk say:* this one is not needed. Its record is dropped, under the same
  lock and fence as every reclaim: not while a retention hold is on anything in the cluster, because this node does
  not know which chunks a hold covers.
- *No row names the chunk:* the worker leaves it for a day, the age at which a chunk without a row is an orphan
  (`KISEKI_ORPHAN_TTL_S`). It is deleted, and then the ordinary reclaim frees it, with the records of devices that are gone; or it
  belongs to an upload that is not over, and a row will name it; or the upload was given up, and nobody ever deletes its parts. After that day
  its record is dropped as above. The day begins again when the node restarts. An upload can go on for longer than that, and its parts were
  acknowledged with as many pieces as it takes to read them; nothing stores the others before a row names them. So the record is
  dropped only if other nodes have enough pieces of the chunk, or if a row says that the chunk was deleted. Otherwise it counts as lost, as below. Once the
  upload is complete the scrub stores the piece again.
What a row names is stored again from other nodes at once, and not at the next pass of the scrub. **What no node has is not given up by
`RemoveDevice`.** The device then stays `Evacuating`, with that number. A call that gives data up is a decision
about data loss and is not part of this ADR.

*A cancel* serves again only what can be read then. The rest is as if this node did not have it: a write of the same content stores it, and
the scrub repairs it. If it were served, both would take it for a good copy. The cancel is answered before that is looked at, because it
can be a whole device to read; until then the node answers as if it did not have them. *Which copies could not be read is not stored:* a node that restarts serves all again that it has a record of,
as with any damage that nobody has read yet.

**D8. `RemoveDevice`** changes nothing: `Removed` was stored when the device was empty, and nothing is
read from it or written to it since. Its file stays open until the next start. The place stays in the
address space, because the offsets of the places after it depend on it, and it counts as no missing device.
The answer has the node, the path and the serial, and:
- what else of this node, or of the system, is on the same disk. Only if nothing is does it say that the disk
  can be pulled. It never says so of a `data.dev` file, of a loop device, or if another disk is at the path than when
  the node opened it. Of a device that is gone it says what the node knew when it was there last;
- which path to take out of `KISEKI_RAW_DEVICES` before the next start.

A second `RemoveDevice` gives the same answer.

**D9. No disk is formatted by mistake.** Kernel names shift when a disk is gone, so the path that was configured can be
another disk after the next start, and a device without our superblock is formatted today. A device that
carries a known signature (a filesystem, a partition table, LVM) is not initialized, and the node says so.
The documentation asks for `/dev/disk/by-id` paths.

**D10. Figures.** A device that takes nothing has no free space in `capacity()`, and is left out where the tier for
audit segments is chosen. The series of a removed device end.

**What changes for callers.** `AddDevice` in both CLIs and on the web answers that it is not supported, and the
advice in `troubleshooting.md` to use it for a full pool goes. `ListDevices` shows the node's members; `--pool` is
refused. A pool's `device_count` is the number of members in its tier that take data, and `PoolStatus.devices` is empty. `CancelEvacuation` comes to
`kiseki-admin`. The in-memory store of the tests keeps its labels.

**What it costs.** An evacuation reads and writes everything on the device once.

**Tests that decide it.** On running servers with two devices per node: `RemoveDevice` of a device with data is
refused, and the data is readable. After an evacuation it is accepted, the file of the device is deleted, and
every object is still readable after a restart. The same with the node killed during the evacuation. On the
store: a power loss (records as they were at the last sync), a target sync that fails, a delete and a rewrite during the copy, two
chunks with one lock, bytes that cannot be read, another device gone, a restart with the removed path still
configured. Mutants: the kernel's answer inverted, allocation on an evacuating device, `Removed` without the
sync, no second look at the record, the count without fragments and without the chunks of D4 that are not served.

**Gate 1 (2026-12-29, adversary, read only): 1 Critical, 9 High, 10 Medium, 6 Low** against the first text of this
section. The approach held; when a device is empty, the locks, disks that fail and what the operator is told did
not. The text above has the changes. Left to the build: how a chunk that this node does not need any more is
told from one that waits for repair (D7).

## Problem

**I-D5 is unenforceable as the system is currently built.** The rule — a device
may be physically removed only when `state == Removed` and `chunk_count == 0` —
is formally proven and has no way to run.

Traced 2026-12-11:

| What the rule needs | Where it lives | Production status |
|---|---|---|
| `state_code` (`DeviceState`) | `ManagedDevice.state` | **never constructed outside `#[cfg(test)]`** |
| `chunk_count` | `ManagedDevice.chunk_count` | **never tracked anywhere** |
| What `RemoveDevice` actually has | `PoolDevice { id, online }` | neither field |

`crates/kiseki-chunk/src/device.rs:233` opens the test module; all four
`ManagedDevice::new` call sites are below it. `DeviceState` appears nowhere in
production outside `device.rs`, `evacuation.rs` and the kernels. The proven
predicate `can_remove_device_state` (`crush_placement_kernel.rs:108`) has no
caller, and its wrapper chain `DeviceState::can_remove` →
`ManagedDevice::can_remove` is dead in both links.

The shipped path is `kiseki-server/src/storage_admin.rs:598`: it checks
`device_id.is_empty()`, then `ChunkStore::remove_device` strips the device from
its pool (`store.rs:820`, `persistent_store.rs:1213`) with no state and no
chunk-count check.

**Consequence**: `RemoveDevice("dev-7")` on a healthy device holding N chunks
returns `Ok`. Every chunk with extents on dev-7 becomes unreachable through any
pool. No evacuation, no refusal — and the proof that would have refused never
executes.

This is not a wiring omission. The system does not model device lifecycle at
runtime at all, so there is nothing to wire.

## Decision

Extend ADR-049's `DeviceEntry` with lifecycle state and chunk accounting, and
make `RemoveDevice` consult the proven predicate.

ADR-049 already introduces a per-node device inventory for metadata placement
(`DeviceEntry` / `NodeDeviceInventory`). It carries mount, media class and
capacity but no lifecycle. Adding a second device registry would give us two
sources of truth about the same hardware — the exact failure already seen with
retention holds (ADR-051). So:

1. **`DeviceEntry` gains `state: DeviceState` and `chunk_count: u64`.**
   `DeviceState` is the existing 5-state enum (`Active`, `Draining`,
   `Evacuating`, `Failed`, `Removed`); `state_code` for the kernel is its
   `as_u8()`.

   > **Naming conflict with I-D2 — unresolved, spec is authoritative
   > (recorded 2026-12-14).** `specs/invariants.md` I-D2 (**Confirmed**)
   > specifies the device lifecycle as `Healthy → Degraded → Evacuating →
   > Failed → Removed`. Three of the five names agree; the first two do
   > not (`Active` vs `Healthy`, `Draining` vs `Degraded`). Both documents
   > claim five states, so this is a naming divergence, not a cardinality
   > one. Per layer precedence a **Confirmed** invariant outranks this
   > **Proposed** ADR, so I-D2's names govern the specification. This ADR
   > must either adopt them or carry a recorded decision to amend I-D2;
   > it currently does neither, and described its own names as "the
   > existing enum" without noting that the catalogue says otherwise.
   > Resolve before implementation — the adversarial review this ADR
   > already requires is the right gate.
   >
   > Do not confuse this five-state **device lifecycle** with the
   > five-state **`PoolHealth`** capacity classification of I-C5 /
   > ADR-024 / ADR-048 (`Healthy`, `Warning`, `Critical`, `ReadOnly`,
   > `Full`). They are different entities that share the name `Healthy`,
   > and an earlier audit conflated them.
2. **`chunk_count` is maintained by the chunk store**, incremented on fragment
   placement and decremented on fragment deletion/GC. It is an accounting
   counter, not a scan: a full scan at removal time is O(chunks) and races with
   concurrent writes.
3. **`RemoveDevice` calls `ManagedDevice::can_remove()`** (already written,
   already proven) and returns `FAILED_PRECONDITION` when false, naming which
   conjunct failed. This makes the kernel the real enforcement site, so the
   proof and the shipped rule coincide.
4. **`PoolDevice` is left alone.** It is `Serialize`/`Deserialize` and
   persisted; widening it is a format migration for data that belongs in the
   inventory. The RPC layer resolves `device_id` → inventory entry instead.

## Alternatives considered

**A. Scan for live fragments at removal time.** No new persisted state, and
exact rather than an accumulated counter. Rejected: O(chunks) per removal, and
it races — a fragment placed during the scan is missed. Could be a *secondary*
check behind the counter.

**B. Widen `PoolDevice`.** Smallest code diff, but it is a persisted format,
so it needs a schema version bump and migration, and it puts lifecycle state in
the placement structure rather than the inventory. Rejected on cohesion:
ADR-049 already owns "what devices exist and what shape are they".

**C. Derive state from `online` plus capacity thresholds.** No new fields.
Rejected: `online` is a liveness bit, not a lifecycle position. `Draining` and
`Removed` are administrative intents that cannot be inferred from reachability,
and I-D5 specifically distinguishes them.

**D. Keep `RemoveDevice` permissive and rely on scrub to re-replicate.**
Rejected: scrub repairs *degraded* redundancy; it cannot recover fragments
whose only copies were on the removed device. Depends on R-3/EC-4+2 having
spare copies, which is precisely what I-D5 exists to guarantee.

## Consequences

**Positive.** I-D5 becomes enforced rather than merely proven. ADR-049's
inventory becomes the single source of device truth. `can_remove_device_state`
leaves `verification/kernel-coverage-allow.txt` legitimately — by gaining a
caller, not by deletion.

**Negative.** `chunk_count` is a maintained counter and will drift if an
increment/decrement path is missed; needs a periodic reconciliation against
actual fragment placement, and a BDD scenario asserting the counter matches a
scan. Device removal becomes a two-step operator workflow (drain → remove)
rather than one call, which is a UX change and needs a migration note.

**Neutral.** Depends on ADR-049 landing first, or at least on its
`DeviceEntry`. If ADR-049 is deferred, this ADR needs its own minimal
inventory and should be re-scoped.

## Open questions

1. Is `chunk_count` per-device or per-(device, pool)? EC fragments from one
   chunk land on several devices; the counter must be fragments-on-this-device,
   not chunks-referencing-it. Naming should say `fragment_count`.
2. Does the inventory live in control-plane Raft or per-node with gossip?
   ADR-049 rev 5 pushes mount aggregation to the OS layer; lifecycle state is
   cluster-wide administrative intent and probably belongs in Raft.
3. Should `Removed` be terminal, or can a device be re-admitted?

## Spec references

- `specs/invariants.md` — I-D1..I-D5
- `specs/escalations/2026-12-11-proven-rules-not-enforced.md` — B1
- `verification/inplace_crush_placement_kernel/` — the proof
- `specs/architecture/enforcement-map.md` — I-D5 row, status UNBUILT
