# Does a compliance staleness floor loosen a stricter view preference?

**Status:** Resolved 2026-12-24 (analyst default; the owner may reverse): the bound is
`min`. See `specs/theorem-gaps.md` G47. Raised 2026-12-22 while wiring I-CS2 and I-K9.

## The text

- `invariants.md` I-K9: "compliance tags set a non-overridable floor
  (minimum strictness). View descriptors set preference within that floor.
  Effective bound = max(view_preference, compliance_floor)."
- `theorem.md` (R), object row: `now − time(floor) ≤ max(view preference,
  compliance floor)`.
- Lean `I_K9`: `r.bound ≤ max r.pref r.compFloor`.
- Kernel `effective_staleness_ms(pref, has_hipaa)`: HIPAA floor 2000 ms,
  result `max(pref, floor)`.

## The question

A staleness bound is a *maximum* age, so a larger number is *less* strict.
Under `max`, a HIPAA namespace with a 0 ms preference reads up to 2000 ms
stale, while the same namespace without HIPAA reads at 0 ms. The compliance
tag makes reads staler. "Minimum strictness" and "non-overridable floor" read
as the opposite intent: the tag should cap how stale a read may be
(`min(pref, cap)`), or the floor is on something else (for example, a
minimum propagation delay that compliance requires).

The 2026-12-18 architect pass recorded this as a possible spec defect for
the analyst; it was never escalated.

## What each reading changes

- **As written (`max`):** no code change. I-K9 is an upper bound in Lean and
  holds for any bound at or below `max`.
- **Cap (`min`):** the kernel, its Spec.lean contract and proof, the I-K9
  invariant text, theorem (R)'s object row, and the bridge change. The
  gateway caller (`await_object_read_floor`) does not.

## Wanted

An analyst ruling on the intended direction, then the matching spec edit.
