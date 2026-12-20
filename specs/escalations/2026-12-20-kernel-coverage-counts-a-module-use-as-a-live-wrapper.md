# kernel-coverage counts a module-level `use` as a live wrapper

**Status:** Resolved (2026-12-20, branch `parity/kernel-coverage-module-use`). Found by the adversary review of D38b S3a.

**Layer:** gate (`verification/kernel-coverage.py`). The figure it produces
overstates enforcement; no spec or proof is wrong.

## What happens

`wrapper_is_live` returns true for the pseudo-caller `<module>`, which is what
a module-level `use` of a kernel function records. A kernel imported at
module level therefore passes depth 2 ("referenced from production through a
live wrapper"), whatever calls that module's functions.

So it lands in neither the "wrapper-only" bucket (8 on 2026-12-20) nor the
"test-only" bucket (28).

## Instances (2026-12-20)

Five kernels are live only through a `<module>` use:

- `can_remove_device_state`
- `fabric_binding_admitted`. Its only caller, `bind_fabric_identity`, is
  called only from its own `#[cfg(test)]` module until D38b S3d.
- `can_promote_caught_up_learner`
- `shard_code_accepts_writes`
- `is_consumer_stalled`

Some may be genuinely live. The gate cannot tell.

## Fix owed

Resolve a module-level `use` to the functions in that module that actually
call the kernel, and apply the depth-2 and test-only rules to those. Then
re-measure the 136/155 figure in `CLAUDE.md`. The figure will drop, and the
drop should be reported rather than hidden.

## Resolution (2026-12-20)

`referencing_fns` no longer records `<module>` for a module-level `use`
(generalised to every `use` by the review follow-ups below).
- Callers under the kernel's own name were already found by the scan.
- An `as` alias is chased to its callers: in the same file for a private
  `use`, anywhere for a `pub use`.
- Module-level code that is not a `use` (a `const` or `static`
  initialiser) still counts as live.

A second defect turned up: `ANY_FN` did not match `pub(crate) fn`,
`pub(super) fn` or `pub(in …) fn`. A restricted-visibility function's body
was therefore credited to whatever preceded it. That is how
`can_promote_caught_up_learner` reached `<module>` through
`drain_driver.rs::plan`. Fixed.

**Re-measured.** Depth 1 is unchanged at **136/155**: each of the five
kernels is also called by name in its file. Depth 2 moved:
- wrapper-only went from 8 to **9**: `can_remove_device_state`, via
  `evacuation.rs::can_remove`, which has no callers;
- test-only went from 28 to **30**: `shard_code_accepts_writes` and
  `is_consumer_stalled`;
- `fabric_binding_admitted` is live through
  `bind_fabric_identity` ← the S3d handler ← a tonic trait method (a root).
  Nothing mounts the handler until step 2d, and the gate cannot see
  mounting;
- `can_promote_caught_up_learner` is live through `drain_driver::plan` ←
  `spawn` ← `run_main`.

**Test.** `kernel-coverage.py --self-test` classifies a synthetic crate
with 9 expected verdicts. It runs in `make kernel-coverage` and in the CI
job of the same name. Both fixes were observed failing it first: 4/7 before
the `use` fix, then 7/9 before the `pub(crate)` fix.

**Not fixed:** name collisions remain a heuristic weakness. For example,
`selector.rs::plan` is counted as a caller of `drain_driver::plan`. Worse,
`spawn` and `handle` match every tokio `.spawn(` and every `handle(` in the
workspace. So the gate reaches "live" for `can_promote_caught_up_learner`
and `fabric_binding_admitted` through collisions, although by the code
(`runtime.rs` calls `drain_driver::spawn`) the first really is live. Depth 2
stays a lower bound on wrongness, not proof of liveness.

### Review follow-ups (2026-12-20, same branch)

The adversary review said merge with follow-ups. Its F1 showed that the
first fix only held for a `use` before a file's first `fn`: `build_index`
never resets the enclosing function, so a later `use` was still credited to
the preceding one. The records overstated the fix. No instance existed in
the tree, and the review re-ran classification with every `use` skipped,
with zero verdict changes. Now:
- **F1:** a `use` statement is never a caller, wherever it stands,
  including every line of a multi-line `use`.
- **F2:** an alias is chased wherever its `use` stands, including on a
  continuation line.
- **F3:** alias chasing carries a visited set. A self-alias or an alias
  cycle used to raise RecursionError.
- **F4:** alias scope follows visibility: private stays in its file,
  `pub(...)` in its crate, `pub` reaches the repository. `pub(crate) use`
  had been chased repo-wide.
- **F5:** the self-test has 16 verdicts, up from 9, and nine gate mutants
  are killed:
  - the `use`-is-caller, alias-chase and `ANY_FN` reverts;
  - same-file scope and global scope;
  - `use` skipped only before the first fn;
  - crate scope made global;
  - no cycle guard;
  - multi-line `use` off.
- Still unpinned: dropping `exclude_file` and `exclude_fn` in the
  recursive alias call.
- Workspace verdicts are unchanged by the follow-ups: still 136/155, 9
  wrapper-only, 30 test-only.
