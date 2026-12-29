# The verified shred-compliance kernel encodes the inverse of ADR-010 §3

**Status** (2026-12-29): **resolved.** The keyserver asks the storage cluster before every
shred and `can_shred_with_compliance` decides (`kiseki-keymanager/src/retention.rs::check`,
ADR-010's amendment of that day). `check_shred_allowed`, a wrapper that only tests called,
is gone. Still owed under ADR-010 §2: a hold that is made from a tag by itself.

Previous status (2026-12-17): **kernel fixed; wiring owed.** Phase 26 step 1:
`can_shred_with_compliance(retention_implied, hold_active, force_override)`
now encodes ADR-010 §3–4, re-proved; `check_shred_allowed` maps HIPAA, GDPR
and revFADP to "implies retention" (ADR-010's table) and takes the
override. Owed item 3 (a production caller, with the override audited)
waits for D26a-i and D26a-vi (the shred command itself ships since 2026-12-26, #363).

Previous status (2026-12-15): **open (implementer).** Nothing in production
calls the kernel, so no shipped behaviour is wrong today. But the Anneal
proof certifies a rule the specs forbid, and the first caller wired to it
would block exactly the crypto-shreds ADR-010 permits, and permit exactly
the ones it blocks. Clauses: (N) for crypto-shred (`I-K5`), (I) for
GC ordering (`I-C2b`).

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, step 2: kernel ⇒ lemma
bridges)
**To**: implementer (kernel fix), with the analyst informed
**Severity**: **Medium**, latent. A proved-but-wrong rule is worse than an
unproved one, because the proof makes it look settled.

---

## What the specs say

- `I-C2b` (Confirmed): "Retention hold must be set before crypto-shred to
  prevent GC race. Ordering: set hold → crypto-shred → hold expires → GC
  eligible."
- ADR-010 §3, Mechanism:
  - "If holds exist: crypto-shred proceeds (KEK destroyed, data
    unreadable) but physical GC is blocked."
  - "If no holds exist AND compliance tags imply retention: crypto-shred
    is **blocked** with an error requiring explicit override."
  - §4: the override is `force_without_hold_check: true` plus an audit
    entry.

So a compliance tenant **with** a hold may shred. One **without** a hold
may not, unless an audited override is given.

## What the kernel does

`crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs:81`:

```rust
pub const fn can_shred_with_compliance(has_hipaa: bool, has_hold_released: bool) -> bool {
    !has_hipaa || has_hold_released
}
```

`verification/inplace_key_epoch_dedup_kernel/Spec.lean` proves it against
`SatisfiesIK5ShredCompliance`: `ok = true ↔ (hasHipaa = false ∨
holdReleased = true)`.

A HIPAA tenant whose hold is still in place gets `false`, so its shred is
blocked. Once the hold is released (no hold left), it gets `true`. That is
the inverse of ADR-010 §3 on both branches. It also misses three things
the ADR requires:
- the override flag;
- tags other than HIPAA that imply retention (GDPR, revFADP);
- the audit entry.

## Callers (read, 2026-12-15)

- `check_shred_allowed` (`crates/kiseki-crypto/src/shred.rs:56`) is the
  kernel's only caller.
- `check_shred_allowed` is called only from its own unit tests
  (`shred.rs:117`, `:128`, `:135`), which assert the inverted behaviour.
- `shred_tenant` takes a `retention_held` flag and is called only from
  acceptance step files.

- The production admin endpoint `api_keys_shred`
  (`crates/kiseki-server/src/web/admin_extra.rs:3152`) checks no hold,
  destroys no key, and records **every** shred as
  `crypto_shred_force_override_event`, whether an override was asked for
  or not. The audit log therefore cannot tell an ADR-010 §4 override from
  an ordinary shred.

No production path gates a crypto-shred on holds at all. That gap is
consistent with the open `2026-12-15-tenant-kek-wraps-no-secret.md`, which
has crypto-shred unbuilt as specified.

## Owed

1. A failing test first: a HIPAA namespace with an active hold must be
   allowed to shred, and one with no hold and no override must be
   refused.
2. Fix the kernel's signature and rule to ADR-010 §3–4:
   `!retention_implied || hold_active || override`.
   - Update `Spec.lean`'s predicate and re-prove the unit
     (`make verify-lean`).
   - The `kernel-bridge-sync` copy is unaffected, because no bridge
     restates this predicate.
3. Wire it when crypto-shred is built (#332's neighbourhood), with the
   override audited (`I-A7` key lifecycle).
4. Until then, `inplace_key_epoch_dedup_kernel` no longer claims `I-C2b`
   (`verification/README.md`, Phase 24 step 2).
