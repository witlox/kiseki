# kernel-coverage counts a module-level `use` as a live wrapper

**Status:** Open (2026-12-20). Found by the adversary review of D38b S3a.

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
