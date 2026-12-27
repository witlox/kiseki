# ADR-014: S3 API Compatibility Scope

**Status**: Accepted
**Date**: 2026-04-17
**Context**: A-ADV-5 (S3 API compatibility scope)

## Decision

Implement a subset of S3 API covering the operations needed by HPC/AI
workloads. Not a complete S3 implementation.

### Supported (full)

| API | Notes |
|---|---|
| PutObject | Single-part upload. A body framed as `aws-chunked` is taken out of its frame, and a checksum that the client gives is compared before anything is stored (2026-12-26). So it is for UploadPart |
| GetObject | Including byte-range reads |
| HeadObject | Metadata retrieval |
| DeleteObject | Tombstone or delete marker (versioning) |
| ListObjectsV2 | Prefix, delimiter, pagination. XML, as version 1 is; the keys only, each with the time it was written (2026-12-26) |
| CreateMultipartUpload | |
| UploadPart | |
| CompleteMultipartUpload | The object has the parts that the client lists, each with the ETag it was told; without a list, every part (2026-12-26) |
| AbortMultipartUpload | |
| ListMultipartUploads | |
| ListParts | |
| CreateBucket | Maps to namespace creation |
| DeleteBucket | Maps to namespace deletion, which is not built: 501 (ADR-059 D6) |
| HeadBucket | Existence check |
| ListBuckets | Per-tenant bucket listing |

### Supported (versioning)

| API | Notes |
|---|---|
| GetObjectVersion | Specific version retrieval |
| ListObjectVersions | Version listing |
| DeleteObjectVersion | Delete specific version |

### Supported (conditional)

| API | Notes |
|---|---|
| If-None-Match, If-Match | Conditional writes: `If-None-Match: *`, and `If-Match` with one ETag. The log judges the condition, so it also holds between nodes (ADR-047 R3-12). Any other form is refused with 501, as is a condition on CompleteMultipartUpload or DeleteObject |
| If-Modified-Since | Conditional reads |

### Not supported (initial build)

| API | Reason | Future? |
|---|---|---|
| CopyObject, UploadPartCopy | Refused with 501: without a body they would store nothing | Yes |
| Lifecycle policies | Complex; competes with Kiseki's own tiering | Maybe |
| Event notifications | Requires message bus integration | Maybe |
| SSE-S3, SSE-KMS, SSE-C | Kiseki's encryption is always-on; S3 SSE headers are acknowledged but don't change behavior | N/A |
| Presigned URLs | Useful; add after core is stable. Decided in ADR-058 D4 (2026-12-26), not built yet | Yes |
| Bucket policies | **Amended 2026-12-26 (owner):** built as a condition that narrows what rights lists give, on every protocol, ADR-059 D9. Different from AWS, where they can also give rights | Specified, not built |
| CORS | Not relevant for HPC/AI workloads | No |
| Object Lock | Covered by Kiseki's retention holds | Mapping possible |
| Select (S3 Select) | Out of scope | No |

### SSE header handling

S3 clients may send SSE headers. Kiseki always encrypts (I-K1).
- SSE-S3 headers: acknowledged, no-op (system encryption is always on)
- SSE-KMS headers with key ARN: if ARN matches tenant KMS config, acknowledged.
  If different: error (tenant can't specify arbitrary keys)
- SSE-C headers: rejected (Kiseki manages encryption, not the client)

## Consequences

- S3-compatible tooling (aws cli, boto3, rclone) works for supported operations
- Unsupported operations return 501 Not Implemented
- SSE headers are handled gracefully without breaking encryption model

## Write-ack consistency (ADR-047 amendment, 2026-05-29)

S3 / object is an **async-apply** surface: PutObject / CompleteMultipartUpload
ack on the **quorum-durable intent** (data + metadata on `min_acks`; no loss),
with global ordering applied asynchronously (ADR-047). A GET that races a
just-acked PUT may be **bounded-stale within I-CS2** (e.g. a brief 404 / prior
version) — consistent with the S3 contract, which does not promise
synchronous read-after-write across nodes. Read-your-writes is available by
routing on the client-held perspective-seq. This is the relaxation POSIX/NFS
(ADR-013) does *not* get; the per-surface split + rationale: ADR-047 §F-3.
