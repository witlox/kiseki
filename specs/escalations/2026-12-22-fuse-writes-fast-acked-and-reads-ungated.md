# FUSE writes are fast-acknowledged and FUSE reads are not POSIX-gated

**Status** (2027-01-02): **closed.** Merged as #518; test
`a_fuse_mount_over_http_is_refused`.

**Earlier status**: Resolved 2026-12-22 for the shipped surfaces:
- the native transport's `_posix` verbs (#518);
- the refusal of a FUSE mount over HTTP (F3).

What remains is a library residual: `KisekiFuse` can still be built over
`RemoteHttpGateway`, and no shipped binary does so. Found while designing
I-V3.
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

## Architect default (2026-12-22): method names, not a field
The native wire is postcard over the prost types
(`kiseki-proto/build.rs` derives serde; `native_remote.rs` encodes
with `postcard::to_allocvec`). Postcard is positional. A `surface` field
added to `ControlFields`, which sits mid-message in every request, would
change the layout, and every mixed-version client/server pair would fail
to decode the other. This is the same hazard as
`2026-12-22-serde-default-on-postcard-control-log-entries.md`.

Instead, the POSIX surface is carried by **method name** on the
tcp-framed transport the FUSE client uses: `put_object_posix` and
`get_object_posix`, with request and response types unchanged. (FUSE
resolves names client-side, so no lookup verb is needed; the first draft
of this note listed two more verbs that were never built.)
- The server registers them next to the existing names. A `_posix` write
  is never fast-acked. A `_posix` read meets the POSIX read floor
  (`await_posix_read_floor`) before it is served.
- The FUSE client (`NativeRemoteGateway` with `WriteSurface::Fuse` or
  `ReadSurface::Posix`) calls the `_posix` names.
- An older server answers "unknown method". The client surfaces that as
  an error; it does not silently fall back to the ungated name.
- The gRPC `GatewayDataService` is not used by FUSE and is left as is.
- A follower's POSIX write is normally forwarded by the wired
  `AppendForwarder` and committed before the ack. The refusal of the
  proxy re-issue applies only where no forwarder is wired.
- **FUSE over HTTP, refused since 2026-12-22 (F3 closed).** Before that it was not covered. `kiseki-client` can mount through
  `RemoteHttpGateway` (S3 PUT/GET; the release binary ships it), so its
  writes are fast-acked and its reads are object reads. Adversary F3,
  2026-12-22; open.
