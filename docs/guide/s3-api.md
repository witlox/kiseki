# S3 API

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki exposes an HTTP object gateway on port 9000 (configurable via
`KISEKI_S3_ADDR`). It implements a subset of the S3 REST surface. The
intended scope is ADR-014. This page describes what the gateway
(`crates/kiseki-gateway/src/s3_server.rs`) does today and labels the rest
"Specified, not built".

> **Warning** — the S3 gateway does not enforce authentication. Any
> credentials (or none) are accepted, and every request runs as the
> bootstrap tenant. Bucket names are cluster-global, not per-tenant. Do
> not expose port 9000 to untrusted networks. Recorded in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

## Endpoint

```
http://<node>:9000
```

In the Docker Compose development stack, the endpoint is
`http://localhost:9000`. When the server has a TLS bundle configured
(`KISEKI_CA_PATH` / `KISEKI_CERT_PATH` / `KISEKI_KEY_PATH`) the listener
requires mTLS client certificates; otherwise it serves plaintext.

## Authentication

**What ships:** none. `kiseki-server` builds the S3 router with an empty
access-key store, and every handler operates as the bootstrap tenant.
The check of signatures (`s3_auth.rs`; Signature Version 4 in a header or a
URL) is used only to label the `stale_leader_redirects_total` metric; its
result does not gate any request. A tenant's admin can make access keys
(`kiseki-admin access-key`), but S3 does not ask for one yet
([ADR-058](../decisions/adr/058-s3-access-keys.md)). Any `AWS_ACCESS_KEY_ID` /
`AWS_SECRET_ACCESS_KEY` values work, including none.

**Specified, not built:** tenant isolation (invariant I-T1, see
[the theorem](../architecture/theorem.md)) requires an authenticated
request identity. ADR-023 names AWS SigV4 as the S3 conformance target.
ADR-045 §D6 records that the default data path attributes every request
to the bootstrap tenant because the SigV4 key store is empty. The function
that would map a SigV4 principal to a tenant, `resolve_tenant`, is marked
`#[allow(dead_code)]`. ADR-014 defers presigned URLs.

## Supported Operations

### Bucket Operations

| Operation | S3 API | What ships |
|-----------|--------|-------|
| Create bucket | `PUT /{bucket}` | Registers the namespace (UUIDv5 of the bucket name) and adds the name to this gateway's in-memory bucket set. A second create of the same name returns `409 BucketAlreadyExists`. |
| Delete bucket | `DELETE /{bucket}` | Removes the name from the in-memory bucket set only. The namespace and its objects are **not** deleted and stay readable by key. |
| Head bucket | `HEAD /{bucket}` | `200` or `404` from the in-memory bucket set. |
| List buckets | `GET /` | XML `ListAllMyBucketsResult` from the in-memory bucket set. |

The bucket set is per process. It is not persisted across restarts and
not shared between nodes, so `HEAD` / `GET /` can report a bucket as
missing while its objects are still readable.

### Object Operations

| Operation | S3 API | What ships |
|-----------|--------|-------|
| Put object | `PUT /{bucket}/{key}` | Single PUT, body limit 5 GiB. `Content-Type` is stored and returned on GET. |
| Get object | `GET /{bucket}/{key}` | Supports a `Range` header. The gateway reads the whole object, then slices it. |
| Head object | `HEAD /{bucket}/{key}` | Metadata only. The gateway reads the whole object for it. |
| Delete object | `DELETE /{bucket}/{key}` | Deletes the key. |
| List objects | `GET /{bucket}` | S3 XML, version 2 (`list-type=2`, `start-after`, `continuation-token`) and version 1 (`marker`). `prefix`, `delimiter`, `encoding-type=url` and `max-keys` (at most 1000). Keys only: content that an overwrite replaced is not listed. Each page reads all names that start with the prefix. |

### Multipart Upload

| Operation | S3 API | What ships |
|-----------|--------|-------|
| Create multipart upload | `POST /{bucket}/{key}?uploads` | Returns S3 XML. |
| Upload part | `PUT /{bucket}/{key}?partNumber={n}&uploadId={id}` | Supported. A part that is sent again replaces the one before it. |
| Complete multipart upload | `POST /{bucket}/{key}?uploadId={id}` | The object has the parts that the body lists, and no others; an empty body means all parts. `InvalidPart` if a listed part is not there with that ETag, `InvalidPartOrder` if the numbers do not ascend. Returns S3 XML plus an `ETag` header. |
| Abort multipart upload | `DELETE /{bucket}/{key}?uploadId={id}` | Supported. |

`GET /{bucket}?location` and `?versioning` answer that there is no region and
that there are no versions. A request with anything else in its query that the
gateway does not read (`?acl`, `?tagging`, `?versions`, a `versionId` other than
`null`, ...) is refused with `501`. Without that, a `PUT` with `?tagging` would
replace the object. Names that start with `x-` and the fields of a signed URL
are let through, and so is `response-*` on a read, which has no effect.

A listing of version 1 whose last key has a character that XML cannot say is
refused with `400`, as the client could not ask for the next page. Ask with
`encoding-type=url`.

`rclone` 1.x was tried against the gateway on 2026-12-26: `copy`, also in parts,
`check`, `lsl`, `size`, `sync` and `purge` work. User metadata (`x-amz-meta-*`)
is **not stored** and no error says so. `rclone` keeps a file's time in it, so
`rclone sync` sends every file again unless it has `--size-only` or
`--use-server-modtime --update`. `aws-cli` and `boto3` have not been tried.

### Checksums and streamed bodies

A PUT or an upload of a part can give a checksum of its content in
`x-amz-checksum-crc32`, `-crc32c`, `-crc64nvme`, `-sha1` or `-sha256`, as
recent AWS SDKs do by default. If it does not match, the answer is
`400 BadDigest` and nothing is stored. Another algorithm is refused with `501`,
and more than one checksum with `400`.
The checksum is not stored and not returned.

Bodies with `Content-Encoding: aws-chunked` are taken, with the checksum in a
header or in the trailer. `x-amz-decoded-content-length` has to be there and to
match. The signatures of the chunks are not checked, as the gateway also serves
requests without a valid signature. `Content-MD5` and a hash in
`x-amz-content-sha256` are not compared with the content.

### Conditional Requests

| Header | Direction | What ships |
|-----------|-----------|-------|
| `If-None-Match` | Write | `*` only: `412` if the key has an object. An ETag is refused with `501` |
| `If-Match` | Write | One ETag: `412` if the key has another object, or none. `*` and several ETags are refused with `501` |
| `If-None-Match` | Read | `304` when the ETag matches or is `*` |
| `If-Match` | Read | `412` when the ETag does not match |
| `If-Modified-Since` | Read | `304` if the object was not written after that second. Not looked at beside an `If-None-Match` |
| `If-Unmodified-Since` | Read | `412` if the object was written after that second. Not looked at beside an `If-Match` |
| `If-Range` | Read | The `Range` counts only if the object still has that ETag or that time. If not, the answer is the whole object |

Of several writes that race for one key on different nodes, each with a
condition, only those succeed whose condition held when the log took them.
Such a write is answered once it is in the log, so it takes longer than one
without a condition. `503` means that the node does not know the outcome: look
at the object before you send the write again. A `CompleteMultipartUpload` or a
`DELETE` with a condition is refused with `501`. So is a `PUT` with
`x-amz-copy-source`: copying is not supported.

### Writes on a follower

A write that reaches a node that is not the shard leader gets
`307 Temporary Redirect` to the leader's S3 address. A read that hits the
same condition gets `503` with `Retry-After: 1` (ADR-008 rev 2).

### Specified, not built

The following are in the ADR-014 scope but have no handler today:

- `DeleteBucket` deleting the namespace (today it only forgets the name).
- `ListBuckets` scoped per tenant.
- `ListMultipartUploads` (`GET /{bucket}?uploads`) and `ListParts`
  (`GET /{bucket}/{key}?uploadId=…`).
- Versioning.
- `501 Not Implemented` for methods without a route: they get axum's default
  response.

## Examples

These examples are limited to the operations that work with standard
clients today.

### aws-cli

```bash
export AWS_ACCESS_KEY_ID=kiseki        # any value; not checked
export AWS_SECRET_ACCESS_KEY=kiseki
export AWS_DEFAULT_REGION=us-east-1
ENDPOINT="--endpoint-url http://localhost:9000"

aws $ENDPOINT s3 mb s3://datasets
aws $ENDPOINT s3 cp ./config.json s3://datasets/config.json
aws $ENDPOINT s3 cp s3://datasets/config.json /tmp/config.json
aws $ENDPOINT s3 ls s3://datasets/
aws $ENDPOINT s3 rm s3://datasets/config.json
```

### curl

```bash
# Create a bucket
curl -X PUT http://localhost:9000/my-bucket

# PUT an object
curl -X PUT http://localhost:9000/my-bucket/config.json \
     -H "Content-Type: application/json" \
     -d '{"epochs": 100, "batch_size": 32}'

# GET an object
curl -s http://localhost:9000/my-bucket/config.json

# HEAD an object (metadata only)
curl -I http://localhost:9000/my-bucket/config.json

# Byte-range read (first 1024 bytes)
curl -s http://localhost:9000/my-bucket/large-file.bin \
     -H "Range: bytes=0-1023"

# DELETE an object
curl -X DELETE http://localhost:9000/my-bucket/config.json

# List objects (XML)
curl -s "http://localhost:9000/my-bucket?prefix=models/"

# Remove the bucket name (objects are not deleted)
curl -X DELETE http://localhost:9000/my-bucket
```

### Python (boto3)

```python
import boto3

s3 = boto3.client(
    "s3",
    endpoint_url="http://localhost:9000",
    aws_access_key_id="kiseki",       # any value; not checked
    aws_secret_access_key="kiseki",
    region_name="us-east-1",
)

s3.create_bucket(Bucket="training")
s3.put_object(Bucket="training", Key="data.csv", Body=b"col1,col2\n1,2\n")
obj = s3.get_object(Bucket="training", Key="data.csv")
print(obj["Body"].read().decode())
for item in s3.list_objects_v2(Bucket="training")["Contents"]:
    print(item["Key"], item["Size"], item["LastModified"])
```

## Bucket-to-Namespace Mapping

**What ships:** a bucket name maps deterministically to a namespace ID
(UUIDv5 of the name), and every request runs as the bootstrap tenant.
Two buckets with the same name are the same namespace, whoever creates
them. The NFS export is the namespace `default`, so S3 bucket `default`
and the NFS root show the same objects.

**Specified, not built:** per-tenant bucket scoping, so that two tenants
can each own a bucket with the same name (ADR-014). This depends on the
authentication above.

Objects map to Kiseki compositions. Each object write appends deltas to
the shard that owns the namespace.

## Encryption Handling

Data at rest is encrypted by the gateway before it reaches the log and
chunk store (invariant I-K1).

**What ships:** S3 server-side-encryption request headers
(`x-amz-server-side-encryption*`, SSE-KMS, SSE-C) are **ignored**. They
are neither acknowledged nor rejected.

**Specified, not built (ADR-014):**

| Header | Specified behaviour |
|--------|----------|
| SSE-S3 (`x-amz-server-side-encryption: AES256`) | Acknowledged, no-op. System encryption is always on. |
| SSE-KMS with matching ARN | Acknowledged if the ARN matches the tenant KMS config. |
| SSE-KMS with different ARN | Rejected. Tenants cannot specify arbitrary keys. |
| SSE-C (`x-amz-server-side-encryption-customer-*`) | Rejected. Kiseki manages encryption, not the client. |

## Not supported

ADR-014 lists these as not supported in the initial build:

| Feature | Reason (ADR-014) |
|---------|--------|
| Lifecycle policies | Kiseki has its own tiering and retention model (future: maybe) |
| Event notifications (SNS/SQS) | Requires message bus integration (future: maybe) |
| Presigned URLs | Deferred until the core is stable (future: yes) |
| Bucket policies / IAM | Kiseki uses its own IAM and policy model |
| CORS | Not relevant for HPC/AI workloads |
| Object Lock | Covered by Kiseki's retention hold mechanism |
| S3 Select | Out of scope |

Replication configuration and S3 storage classes are also not
implemented: Kiseki manages replication internally and uses affinity
pools.
