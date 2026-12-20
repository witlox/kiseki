# Multipart upload ownership is enforced only on the native handlers

**Status:** open (architect).
- The native half is fixed (#453, 2026-12-20).
- Key-epoch grace (item 3) is fixed on branch `parity/signing-grace`.
- The S3 half and namespace ownership at init are not fixed.

**Found by:** an adversary review of the signed native `upload_id`,
2026-12-20. The S3 bypass, the cross-namespace init and the unenforced
grace were each shown by a probe in a scratch copy of the tree.

## What holds now

- Native `init_multipart` returns an HMAC-signed, tenant-bound
  `upload_id` (ADR-042 §11.1, `native/multipart_upload_id.rs`).
- Native part, completion and abort verify it against the SAN-checked
  tenant. A refusal is `PermissionDenied` and is audited (I-NG7).
- Native `put_part_buffered` now checks the certificate.

## What does not

1. **The S3 surface reaches the same upload state with the raw id.**
   - `S3Gateway` and the native `ServerImpl` share one gateway
     (`runtime.rs`).
   - S3 UploadPart, Complete and Abort (`s3_server.rs`) take a raw
     `upload_id`, and UploadPart and Abort do not consult the caller's
     tenant.
   - The native envelope is signed, not encrypted, so its
     `internal_handle`, the raw id, is readable by anyone who sees the
     wire id.
   - Probe result: S3 UploadPart with the handle `Ok`; S3 Abort `Ok`;
     the owner's next part then fails.
   - This is not a regression, since the raw id was a bearer token on
     both surfaces before. But upload ownership is a gateway property,
     not a native-envelope property.
2. **Init does not check that the namespace belongs to the caller's
   tenant.**
   - Tenant B, with a matching certificate, can init, write parts and
     complete into tenant A's namespace. `upload_part_internal` then
     encrypts under the namespace owner's keys.
   - This is the same open item as "namespace-to-tenant ownership in
     `ops.write`", recorded in the I-NG19 review.
3. **Key-epoch grace was never enforced. Fixed 2026-12-20, branch
   `parity/signing-grace`.** Every per-epoch lookup now refuses a
   retired epoch at its deadline, judged by the wall clock, so no
   `prune_expired` call is needed. `rotate` prunes under its lock. Test
   `an_epoch_past_its_grace_is_refused_without_a_prune`; mutants
   `ADR042-grace-enforced` and `ADR042-grace-boundary`. The error
   mapping is unchanged: `Unauthenticated{token_epoch_stale}` is still
   owed. The original finding follows.
   - `SigningKeys::prune_expired` has no production caller. `rotate`
     keeps retired keys, and the per-epoch accessors ignore
     `retired_at`.
   - So an `upload_id`, or a POSIX handle token, minted under any past
     epoch verifies until restart.
   - ADR-042 §11.1 also asks for `Unauthenticated{token_epoch_stale}`
     after grace, where the code would answer `PermissionDenied`.
4. **A key-derivation mismatch, recorded only.**
   - ADR-042 §11.1 gives `salt="kiseki-multipart-upload-v1"`.
   - `signing_keys.rs` uses salt `kiseki-native-signing-keys-v1` with
     info `kiseki-multipart-upload-id-v1`.
   - Which layer is wrong is an architect call: spec over ADR, and no
     spec states the derivation.

## Decision owed (architect, D35)

- Where upload ownership is enforced: the gateway's multipart table
  (tenant and namespace recorded at start, checked on every verb, on
  every surface), or per surface. The gateway route closes 1 and 2
  together.
- Whether the native envelope should be encrypted (ADR-042 says
  "opacity"), or whether opacity stops mattering once the gateway
  enforces ownership.
- ~~Who calls `prune_expired`, and at what cadence.~~ Settled by
  ADR-042 §11.1 and built: lookups enforce grace, and nothing needs to
  prune for correctness.
