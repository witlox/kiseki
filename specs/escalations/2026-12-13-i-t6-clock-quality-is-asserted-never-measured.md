# I-T6: clock quality is asserted, never measured

**Date**: 2026-12-13
**Raised by**: implementer, from the question "well this one is pretty
important, why isn't it wired up?" about `should_refuse_skew_writes`
**Severity**: HIGH — correctness, and an invariant marked `Confirmed`
that is not implemented
**Status** (2027-01-02): **partly open.** The distance to the other clocks is measured
(`clock_watch.rs`). What is left is in GH #547.

**Earlier status**: open — an implementation gap against two **accepted** ADRs.
Since 2026-12-29 the nodes compare their clocks
and show the difference (Phase 30, `clock_watch.rs`), and `should_refuse_writes`
is gone: who takes a write refuses it (ADR-047 R3-3). Still open: §1, every
timestamp says `Ntp`.
**No new ADR is needed**; an earlier revision of this file wrongly asked for
one. See §5a.

---

## The question, and why the obvious answer is wrong

Phase 18h lists `should_refuse_skew_writes` as a small item: *"a thin alias
over `classify_skew_code`, which is wired (`clock_skew.rs:129`);
`ClockSkewDetector::should_refuse_writes` (`:150`) duplicates it and is
never constructed."* The implied fix is to delete the duplicate, or to
construct the detector.

**Both would be wrong, and the second would be actively harmful.** There is
nothing for the detector to detect. The reason the refusal is not wired is
that its *input does not exist*.

## 1. Nothing measures clock quality

`ClockQuality` (`kiseki-common/src/time.rs:174`) has four variants —
`Ntp`/`Ptp`/`Gps`/`Unsync`. Every production construction site hardcodes
one:

| Site | Value |
|---|---|
| `kiseki-audit/src/store.rs:157` | `Ntp`, literal |
| `kiseki-audit/src/raft/state_machine.rs:130` | `Ntp`, literal |
| `kiseki-audit/src/persistent_store.rs:108` | `Ntp`, literal |
| `kiseki-audit/src/raft_store.rs:156`, `:316` | `Ntp`, literal |
| `kiseki-composition/src/hydrator_registry.rs:229` | `Ntp`, literal |
| `kiseki-composition/src/hydrator.rs:948` | `Ntp`, literal |
| `kiseki-audit/src/event.rs:163` | **`Unsync`**, literal |

Every delta and every audit event therefore records `quality: Ntp` as a
fact **no code has checked**. No node queries its NTP daemon, reads
`adjtimex`, or consults a PTP offset. The field is a constant wearing the
shape of a measurement.

The single `Unsync` is `crypto_shred_force_override_event`, and it is the
honest one: that constructor has no clock reading available, so it says so.
It is also the function with the zeroed `timestamp` recorded in ADR-057 §1.

Every other appearance of `ClockQuality` in production is
serialization — `kiseki-log/src/persistent_store.rs:143,:237` and
`kiseki-log/src/grpc.rs:246,:302` map the enum to and from integers for
disk and wire. The value is round-tripped faithfully and **never branched
on for a decision**.

## 2. Nothing produces a skew observation

`SkewObservation` (`clock_skew.rs:29`) is constructed at exactly one place:
`clock_skew.rs:81`, inside `ClockSkewDetector::observe`. Outside its own
file, `ClockSkewDetector` appears only as a `pub use` re-export
(`kiseki-common/src/lib.rs:81`). **It is never constructed in
production.** So `observations` is always empty, `max_skew()` always
returns `Duration::ZERO`, and `severity()` always returns `Normal`.

## 3. Therefore wiring the refusal today would be a sham

The chain is:

```
classify_skew_code            time_kernel.rs:78   (verified kernel)
  ← severity()                clock_skew.rs:122   called at :129
    ← should_refuse_writes()  clock_skew.rs:152
      ← nothing
```

and separately

```
classify_skew_code
  ← should_refuse_skew_writes time_kernel.rs:90   (kernel's own alias)
    ← nothing
```

`classify_skew_code` is referenced from exactly two places and **both are
inside `kiseki-common` itself**. It passes the depth-1 coverage gate for
that reason, which is precisely the failure mode Phase 22b exists to close.

There is **no skew check anywhere** in `kiseki-log`, `kiseki-gateway` or
`kiseki-server` — zero matches for `skew` in non-comment lines across all
three crates.

Calling `should_refuse_writes()` from the write path now would produce a
gate that is live, reachable from a root, covered by the depth-2 check, and
**refuses nothing, ever**, because its observation set is permanently
empty. It would read as enforced in every report this programme produces.
This is the same hazard 18h already flags for
`shred_detection_latency_bound_ms`, and here it is worse: that one computes
a bound from real inputs, while this one would evaluate a predicate over an
empty set.

## 4. The test lever the plan assumes does not exist either

Phase 18h states that `chaos.rs:28-31` *"already injects clock skew, which
gives the BDD lever for free."* It does not. `ChaosState` holds
`clock_skew_enabled` and `clock_skew_ms` (`:29-30`), and `clock_skew_on` /
`clock_skew_off` (`:114`, `:125`) set them. **Nothing outside `chaos.rs`
reads either field** — there are no references to `clock_skew` anywhere in
`crates/*/src/` beyond that file. The HLC is never offset. The injector is
write-only: it logs `"chaos: clock skew ENABLED"`, increments
`faults_injected`, and changes nothing observable.

So there is currently no way to write a falsifiable test for skew refusal
even if the refusal were wired.

## 5. I-T6 does not require the refusal — but two accepted ADRs do

`specs/invariants.md:180`, verbatim, and marked **`Confirmed`**:

> **I-T6** — Nodes self-report clock quality (Ntp/Ptp/Gps/Unsync). Unsync
> nodes are flagged — staleness bounds involving their timestamps are
> unreliable. Drift detection uses HLC/wall-clock pairs.

Measured against the code, all three clauses are unimplemented:

| I-T6 clause | Status |
|---|---|
| nodes self-report clock quality | **no** — every site hardcodes `Ntp` |
| Unsync nodes are flagged | **no** — the enum is serialized, never branched on |
| drift detection uses HLC/wall-clock pairs | **no** — `SkewObservation` models exactly this and is never constructed |

I-T6 also does **not** require refusing writes, so no *invariant* mandates
the behaviour the code implements. That is why no scenario tests it and no
enforcement-map row tracks it.

### 5a. The correction: this is specified, and not by a missing document

An earlier revision of this file asked for a new ADR for the measurement
layer. **That was wrong, and the error is worth recording** because it is
the same mistake in the opposite direction: having found code with no
specification, I proposed writing one without first checking whether the
specification already existed. It did, in two places, both `Accepted`:

| Half | Already specified | Verbatim |
|---|---|---|
| measurement + flagging | **ADR-035:87**, `:144`, `:147` | *"Node self-reports clock quality `Unsync` (I-T6)"*; `DegradationKind` includes `ClockUnsync`; `NodeHealth.detected_at: HLC` |
| write refusal | **ADR-047:94** | *"max-skew bound `B`: an intent whose `physical_ms` exceeds local HLC by > B is clamped (logical-extended) + alerted; **a node beyond B (NTP failure) is fenced from ingress**"* |

ADR-047 also names the consequence of not doing it: `:61` lists *"HLC
**clock skew** picking the wrong LWW winner (deterministic but
incorrect)"* as a tracked risk, and `:48` makes O1's correctness
explicitly *"depend on §1 skew bound"*.

`ClockSkewDetector`'s `soft_limit` / `hard_limit` are plainly an
implementation of that bound `B`. The type was built for ADR-047 §94 and
then never connected to it.

So the root cause is **not** an absent decision. It is that two accepted
ADRs specify a mechanism, the types for it were written, the predicate for
it was proven — and no one implemented the one piece that makes it run,
which is reading the clock. The invariant most nearly covering it was
marked `Confirmed` throughout, so nothing ever asked.

This is the I-Auth4 class again, in its sharpest form yet: not a rule
nobody wrote down, but a rule written down three times — ADR, type, proof —
and enforced zero times.

## 6. Why this is not cosmetic

Timestamps whose quality is asserted rather than measured are load-bearing
elsewhere:

- **staleness bounds** — I-T6's own second clause says bounds involving
  `Unsync` timestamps are unreliable. Since nothing is ever marked
  `Unsync`, every bound is computed as if every clock were good.
- **HLC ordering** — the hybrid logical clock's wall-clock component is
  taken on trust.
- **retention and audit** — ADR-057 §4 adds central timestamp stamping in
  `append`; those stamps will carry `quality: Ntp` by the same literal.

The system is not *wrong* about clock quality. It has never asked.

## What is asked

1. **I-T6's `Confirmed` status is incorrect and should be corrected
   immediately** — it is the only item here that is free, and leaving it
   says the opposite of the truth. Mark it UNBUILT or DOCUMENTED pending
   (2).

2. **Implement ADR-035 §87 and ADR-047 §94. No new ADR.** Both are
   `Accepted` and between them specify the whole mechanism: per-node clock
   self-report feeding `DegradationKind::ClockUnsync`, and ingress fencing
   for a node beyond the skew bound `B`. The only genuinely open detail is
   the transport for peer skew exchange — piggyback on Raft heartbeats
   versus a separate probe — which is an implementation choice inside
   ADR-047's existing decision, not a new one. If it turns out to need
   recording, it is an **amendment to ADR-047**, in the same way ADR-042
   rev and ADR-031 rev are handled in Phase 21.

   Sizing is still not an 18h line item — it crosses `kiseki-common`,
   `kiseki-control` and the ingress path — but it is a *completion*
   tranche like 21d (ADR-034), not a new-ADR tranche like 21a/21b.

3. **Add the invariant that requires the refusal.** It is in scope —
   ADR-047 §94 settles that — but no invariant states it, which is why it
   went untested. The gap is in `specs/invariants.md`, not in the ADR set.
   Per the standing "no removals" rule the implementations stay, but
   `ClockSkewDetector::should_refuse_writes` and
   `should_refuse_skew_writes` should be documented as awaiting (2) rather
   than left looking like oversights — the `wipe_decrypt_cache` lesson from
   `2026-12-13-comments-that-claim-wiring-that-does-not-exist.md` §1.

4. **Correct Phase 18h.** Two of its claims about this item are false: that
   `classify_skew_code` "is wired" (it is referenced only from within its
   own crate, by two functions that are themselves dead), and that chaos
   gives the BDD lever "for free" (the injector is write-only). The item
   should be removed from 18h and replaced by (2).

5. **The chaos injector is itself a finding.** A fault injector that
   reports `faults_injected += 1` and injects nothing will make any future
   chaos test pass for the wrong reason. It should either be wired to the
   HLC or marked clearly as unimplemented.

## Scope limit

This file covers I-T6 and the clock-skew stack only. The other 18
invariant families are untouched by this reading. The I-Auth4 parallel is
noted because it establishes the pattern, not because that row was
re-audited here.
