# FUSE writes are fast-acknowledged and FUSE reads are not POSIX-gated

**Status**: Open. Found while designing I-V3. It does not block I-V3 WIRED,
which is scoped to NFS and pNFS.
**Date**: 2026-12-22
**From**: architect (enforcement-parity, I-V3 design)
**To**: architect, implementer
**Clause**: (R), I-V3 and I-CS1; ADR-047 F-3; ADR-013. This is not a
rule-8 conflict. The code breaches the ADRs, and the ADRs agree with the
spec.

## What the code does
- `WriteSurface::is_async_ack_eligible` gives the ADR-047 fast ack to S3
  and Native only (`crates/kiseki-gateway/src/ops.rs:64`). POSIX surfaces
  "must never fast-ack ahead of the commit".
- The FUSE client writes through `NativeRemoteGateway`, which drops
  `WriteSurface::Fuse` (`crates/kiseki-client/src/native_remote.rs`,
  ~:191-206). The native proto has no surface field. The server therefore
  sees a FUSE write as `Native` and fast-acks it
  (`crates/kiseki-server/src/native/server.rs`, ~:902, :975).
- FUSE reads also arrive as plain native reads, so the server cannot
  apply the POSIX read floor that I-V3 adds for NFS and pNFS.

## Mitigation today
The FUSE client's connection pool dials a single seed
(`native_remote.rs:94-107`), so it reads through the node it wrote
through. That holds only until a reconnect or failover.

## Owed
- A `surface` field on the native proto's Put and Get.
- The server honours it: no fast ack for FUSE, and the POSIX read floor
  for FUSE reads.
