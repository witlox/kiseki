# ADR-021 §1's drop-on-overflow advisory audit conflicts with route (a)

**Status**: Open. Built to the spec, not to the ADR. An ADR amendment is owed.
**Date**: 2026-12-21
**From**: implementer (enforcement-parity, I-WA8, PR #506), raised by the
adversary review of that build (Medium-3)
**To**: architect
**Clause**: (A), I-WA8; ADR-021 §1. This is not a rule-8 conflict: no
Confirmed invariant contradicts another. An ADR's choice is contradicted
by the theorem, and specs are ground truth.

## What ADR-021 §1 decided

> Advisory-audit emission uses `kiseki-audit`'s existing tenant-shard path
> but with its own bounded queue and drop-and-record-on-overflow policy (no
> awaits out of the advisory runtime into the data path).

## What the specs require

- `I-WA8` states that lifecycle events "produce one audit event per
  occurrence on the tenant's audit shard … with the same durability and
  retention as all other tenant audit events".
- `theorem.md` §4 (A) classes advisory lifecycle events as immediate,
  route (a). Their record must be in 𝒜 at once, and a record must not be
  dropped. Only a *windowed* class may aggregate, and only hints are
  outside E_sec (G40a).
- A queue that drops on overflow breaks `Recorded E .advisory` whenever
  it drops.

## What was built (PR #506)

- `AdvisoryGrpc::record` commits each lifecycle record with
  `append_committed` before the occurrence takes effect. If the record is
  not durable, the call is refused. Nothing is dropped.
- To keep ADR-021's intent, that advisory must not delay the data path:
  - lifecycle calls are admitted at **50/s, burst 100 per node** before
    being decided or recorded. That is a twentieth of the node's D32b
    audit rate. Excess calls are refused with `RESOURCE_EXHAUSTED` and
    recorded nowhere, since they had no effect.
  - lifecycle calls are serialized.
  - so advisory records alone cannot exhaust the node's audit budget,
    which the data path's route-(a) records (native lease grants) share.

## Still open

1. **The ADR-021 §1 audit bullet is the wrong layer.** It should say that
   lifecycle records go by route (a) through the node's audit log under an
   admission rate, and that only hints may be dropped or aggregated. The
   architect owes the amendment. Until then the code follows the spec.
2. **Cross-runtime coupling.** The reviewer inferred this; it is not
   reproduced. `GrpcForwardTransport::channel` dials lazily and caches the
   channel node-wide (`crates/kiseki-server/src/audit_forward.rs:2161-2231`).
   If an advisory call is the first forward to a new audit leader, tonic
   may spawn that channel's worker on the advisory runtime, which has 2
   threads. The data path's audit forwarding would then run on it.
   - Possible fixes: build the channel on the main runtime, or hand
     advisory records to the forwarder through a channel.
   - Either is owed to the architect.
3. **Is the 50/s admission default right?** It is an architect default,
   not an owner decision. Recorded in `enforcement-parity.md`.
