# Comments that claim wiring that does not exist

**Status** (2027-01-02): **closed.** Findings 1 and 4 were met earlier. The dead functions of
findings 2 and 3 are removed (Phase 31, step 6): `delete_owners`, and of `log_bridge`
`emit_chunk_and_delta_with_forwarding` and `emit_chunk_and_delta`, which only tests called.
`emit_delta` has two callers in its own file and is private now.

**Earlier status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **open** — finding 1 (decrypt cache not wiped after crypto-shred) violates clause (N)'s shred condition, corollary C2; the mechanism is decided by ADR-057 R4 (Accepted) and unbuilt. Findings 2–4 are documentation-level.

**Date**: 2026-12-13
**From**: implementer (enforcement-parity, stale-comment pass)
**To**: architect
**Severity**: High for finding 1 — cached plaintext is never wiped after a
crypto-shred, and the comment on the function that would wipe it asserts
that the runtime calls it. Medium and Low for the rest.

A deliberate pass over all 41 710 comment lines in `crates/*/src/`,
prompted by three instances found incidentally in three days: the
keymanager's `tenant_id: None` justification (ADR-057 §Problem), the two
`integrity.rs` tests asserting an alert path that does not exist (ADR-057),
and `openraft_store.rs:422`'s "Pre-checks … key range" on a function with
no range check (fixed in Phase 18e).

The question asked of each comment: **does the code do what this says?**

---

## 1. The decrypt cache is never wiped after a crypto-shred — HIGH

`crates/kiseki-gateway/src/mem_gateway.rs:820-830`.

```rust
/// Wipe the plaintext decrypt cache. Called by the runtime on
/// crypto-shred signals from the keymanager (e.g., a tenant-key
/// rotation that destroys the previous epoch). Every cached
/// plaintext byte is zeroized via the `Zeroizing` drop. Returns
/// the number of entries wiped, for the audit event.
pub fn wipe_decrypt_cache(&self) -> usize {
```

Two claims, both false:

| Claim | Measured |
|---|---|
| "Called by the runtime on crypto-shred signals from the keymanager" | **zero references anywhere in the repo**, including tests. It is a plain inherent `pub fn` on `MemGateway`, not a trait method, so no dynamic dispatch can reach it. `kiseki-server` has no crypto-shred signal handling at all — only the `kiseki_crypto_shred_total` metric (`metrics.rs:640`) and the `kiseki-admin` CLI subcommand. |
| "Returns the number of entries wiped, for the audit event" | there is no audit event. This is the gap ADR-057 exists to close. |

The cache is otherwise fully live: inserted at `mem_gateway.rs:2105` and
`:2981`, read at `:1995`. `wipe_decrypt_cache` at `:828` is the only code
that clears it, and nothing calls that. The only other reset is
`*gw.decrypt_cache.lock() = DecryptCache::new(ttl)` at `:4638`, a test
helper.

**Consequence.** After a tenant key is crypto-shredded, plaintext chunk
bytes remain readable from the gateway's decrypt cache until the TTL
(`read_decrypt_cache_ttl`, `:521`) expires them. Crypto-shred's guarantee
is that the data becomes unrecoverable when the key is destroyed; here a
server-side plaintext copy outlives it by up to one TTL.

This is the same class as I-CC7 / N2 — the client-side post-shred L1 read
the plan's 18h tranche covers — but **server-side**, and not currently
tracked by any plan item or invariant row. It is worse than an unwired
rule, because the comment asserts the wiring exists: anyone auditing shred
behaviour by reading this function would conclude it is handled.

**Not fixed here.** Wiring it needs the shred-signal path ADR-057 §1
specifies, and the right fix is a subscriber, not a call bolted onto the
admin endpoint. What *is* fixed here is the comment, so it stops
advertising a protection the system does not have.

## 2. `log_bridge`'s doc contradicts the spec it cites — MEDIUM

`crates/kiseki-composition/src/log_bridge.rs:1-5` (module) and `:14-21`
(`emit_delta`).

The module doc: *"When attached to a `CompositionStore`, composition
mutations (create, update, delete) emit deltas to the log shard. This
wires the Composition → Log data path **per api-contracts.md**."*

`emit_delta`'s doc: *"Called by `CompositionStore` after a successful
create/update/delete."*

Three independent contradictions:

1. `specs/architecture/api-contracts.md:38` — the document the module doc
   cites as its authority — says the opposite: `CompositionOps` is
   **"sync (in-memory only; log emission handled by gateway — ADR-032)"**.
2. `crates/kiseki-composition/tests/pipeline_integration.rs:93` is named
   `composition_does_not_emit_deltas_to_log`, comments *"Composition is now
   sync — it does NOT write to the log. Log emission is the gateway's
   responsibility"*, and asserts `deltas.len() == 0`.
3. `emit_delta` has **zero callers**.

So the design moved emission to the gateway, the spec was updated, a test
was written to assert the new behaviour by name — and the module that
implemented the old design kept a doc comment describing it as current,
citing the very file that contradicts it.

`log_bridge` is **not** dead: 5 of its 7 `pub fn` have callers outside the
file. The dead ones are `emit_delta` and
`emit_chunk_and_delta_with_forwarding` (`:156`, also zero callers).

## 3. `delete_owners` names a caller that inlines it instead — LOW

`crates/kiseki-chunk-cluster/src/slab_store.rs:264-269`. The doc says
*"Called from [`SlabRefIndex::delete`] so a GC'd slab leaves no orphan
owner rows behind."* Zero callers. Two lines below, the attribute
disagrees with the doc above it:

```rust
#[allow(dead_code)] // surfaced for symmetry; SlabRefIndex::delete inlines the same removal.
```

**No behavioural defect** — verified: `delete` at `:330` removes
`owners_table` inline, with its own comment saying why. Only the doc's
"Called from" is wrong. One-line fix.

## 4. `ClockSkewDetector` is never constructed — LOW, already tracked

`crates/kiseki-common/src/clock_skew.rs:150`
`should_refuse_writes`. `ClockSkewDetector` appears outside its own file
only as a `pub use` re-export in `lib.rs:81`; it is never constructed in
production. The doc — *"Returns `true` if the current skew is critical and
writes should be refused"* — is hedged and so not strictly false, but
describes a decision nothing makes. Already recorded as a Phase 18h item:
a thin alias over `classify_skew_code`, which *is* wired at
`clock_skew.rs:129`.

---

## Detector calibration, and why two of the three are not worth keeping

The pass used three scripted detectors, each modelled on a confirmed case,
followed by reading every candidate. The precision is worth recording,
because the obvious detectors are the useless ones.

| Detector | Candidates | Real | Precision |
|---|---|---|---|
| **D1** — doc asserts a call site; fn has no caller outside its own file | 12 | **3** | ~25% |
| **D2** — doc asserts a check (`validates`, `rejects`, `enforces`, `pre-checks`); body has no construct that could reject | 24 | **0** | 0% |
| **D3** — backtick identifier in a comment that appears nowhere as code | 157 | **0** | ~0% |

**D1 is worth keeping.** Its false positives are nearly all same-file
callers (`refresh_pools_snapshot`, `reset_window`) or docs honestly hedged
as intent — `shard_inline_threshold.rs:126` says "*Intended* to be called
by the leader's periodic recompute", which claims nothing false. D1 is the
depth-2 reachability check applied to prose rather than to call graphs,
and it found the two real defects above. It belongs in Phase 22b beside
the root-reachability work.

**D2 does not work, and the reason is instructive.** Every candidate was a
getter whose doc legitimately describes what its *consumer* does with the
value (`applied_log_index`, `node_id`, `snapshot_size_cap`, `meta_exists`),
a trait-method signature with no body at all (`fsync`,
`put_intent_and_fan`), or a doc describing a *sibling's* behaviour
(`pool.rs:79` `is_empty`: "Always false — `new` rejects an empty member
list"). A doc comment is allowed to describe the contract around a
function, not only the statements inside it. The detector encoded the
wrong theory of what a comment is for.

**D3 is dominated by legitimate external names.** `IORING_OP_WRITE`,
`pread`, `writev`, `inet_pton`, `FOPEN_KEEP_CACHE`,
`fuse_session_new_versioned`, `deviceid4` — libc, io_uring, libfuse and
RFC symbols, correctly cited in comments explaining syscall and
wire-protocol behaviour. Filtering those leaves nothing.

## What is asked

1. **Finding 1 needs a decision and is security-relevant.** The comment is
   corrected in this change; the wiring is not. Options: a shred-signal
   subscriber per ADR-057 §1 and §5; or, if the decrypt cache is considered
   acceptable exposure for one TTL, say so explicitly in ADR-031 or ADR-038
   and shorten the default TTL. It should not stay undecided with a
   corrected comment as the only artefact.
2. **Finding 2's dead functions.** `emit_delta` and
   `emit_chunk_and_delta_with_forwarding` are the old Composition → Log
   design. Per plan decision "no removals", they are kept and the docs
   corrected here — but they are genuine candidates for deletion once an
   architect confirms the gateway path fully replaces them.
3. **D1 belongs in Phase 22b** as a gate, with a shrink-only allowlist in
   the same discipline as `kernel-coverage-allow.txt`. ~25% precision is
   too low to gate on as written; scoped to docs that state a caller as
   fact (not "intended to"), it would be far higher.

## Scope limit of this pass

Comments only, in `crates/*/src/`. Not covered: `#[cfg(test)]` regions
(skipped deliberately — but note ADR-057 records two tautological tests in
`integrity.rs` whose comments claim a production alert path, so test
comments carry the same defect and `self-witnessing-steps` does not look at
unit tests); the two test-only crates; `verification/`; and all
`specs/`/`docs/` prose, which #311 addresses separately.
