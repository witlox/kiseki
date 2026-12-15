# ADR-050: Device lifecycle state + chunk accounting for safe removal (I-D5)

**Status**: Accepted (2026-12-15) at rev 2 — adopts I-D2's lifecycle; open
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
