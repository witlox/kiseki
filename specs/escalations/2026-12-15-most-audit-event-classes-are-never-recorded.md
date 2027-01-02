# Clause (A): most audited event classes are never recorded

**Status** (2027-01-02): **closed.** Operations on data are on record too (I-NG7). The
classes that still have no producer are in GH #336.

**Earlier status** (2026-12-26): **open for data operations only** (`I-NG7`, GH #336),
which wait for a decision of the owner. The other classes that something
produces are recorded (`I-A7`, WIRED). What follows is of 2026-12-15.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (audit, ADR-057)
**Severity**: **High** — clause (A) fails for eight lemmas; the audit log is also in memory only.

---

## What is wrong

The shipped audit log is one in-memory `AuditLog`. Most event classes the lemmas require (`Recorded E <class>`) have no emitter on the shipped path; node events go to a `Vec`, `set_tuning_params` emits nothing, and a `NullAuditSink` is wired in places.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #336):

- `I-A6` — clause (A), verdict UNBUILT
- `I-A7` — clause (A), verdict UNBUILT
- `I-T4c` — clause (A), verdict UNBUILT
- `I-D2` — clause (A), verdict UNBUILT
- `I-N6` — clause (A), verdict UNBUILT
- `I-NG7` — clause (A), verdict UNBUILT
- `I-NG23` — clause (A), verdict UNBUILT
- `I-WA8` — clause (A), verdict UNBUILT
- `I-A3` — clause (A), verdict UNBUILT (added 2026-12-15: holds by absence; the plaintext-confinement check is owed once data-path events are recorded)

## Which layer is wrong

Code. Each row is a Confirmed audit obligation; ADR-057 fixes the emission discipline but not these emitters.

## Failing test owed

One scenario per event class that triggers the event on a real cluster and requires an audit record. Each fails today.

## Decision owed

The order in which the classes are emitted, and whether durable audit storage (quorum, `I-A1`'s other conjunct) lands first.
