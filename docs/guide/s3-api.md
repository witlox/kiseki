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

> **Warning** — without TLS the S3 gateway asks nobody who they are: every
> request runs as the bootstrap tenant, whatever credentials it has. That is
> for development; a node with the `production` profile does not start without
> TLS. Do not expose a plaintext port 9000 to untrusted networks.

## Endpoint

```
http://<node>:9000
```

In the Docker Compose development stack, the endpoint is
`http://localhost:9000`. When the server has a TLS bundle configured
(`KISEKI_CA_PATH` / `KISEKI_CERT_PATH` / `KISEKI_KEY_PATH`) the listener
serves `https://` only; otherwise it serves plaintext.

## Authentication

Over TLS a request shows one of two things
([ADR-058](../decisions/adr/058-s3-access-keys.md)):

| The request has | It runs as |
|---|---|
| a signature (AWS Signature Version 4, in a header or in the URL) | the tenant whose access key signed it |
| no signature, but a client certificate that names a tenant (`spiffe://kiseki/tenant/<uuid>`) | that tenant |
| neither | nobody: `403 AccessDenied` |

- A signature that is there has to hold. The certificate does not stand in for
  a failed one, and a key of another tenant than the certificate's is refused.
- A certificate is optional, but one that is presented must come from the
  cluster's CA, must not be revoked (the server reads its revocation list when it starts), and must not name several tenants;
  otherwise there is no connection. A certificate of a node or an administrator
  names no tenant, so such a client needs an access key.
- The body has to be the one that was signed. Otherwise nothing is stored.

An access key opens what the tenant's rights lists give `anyone`: it does not say who uses it.
A [short-lived key](#keys-for-a-person-or-a-job) does. A bucket without a list is open to
nobody, so **set who may do what first**, with
[`kiseki-admin rights`](../api/cli.md#rights)
([security model](../security/model.md#spoofing-identity)).

The tenant's admin makes the keys:

```bash
kiseki-admin access-key create --control node1:9100,node2:9100,node3:9100 \
  --ca ca.pem --cert tenant-admin.pem --key tenant-admin.key
```

See [Access keys](../admin/key-management.md) and
[`kiseki-admin access-key`](../api/cli.md#access-key). A new key works at once
on every node. A revoked one stops as soon as a node hears of it, and after
60 s at the latest: a node that cannot confirm its list of keys for so long
answers signed requests with `503`.

| Answer | Reason |
|---|---|
| `403 AccessDenied` | neither a signature nor a tenant's certificate, or one of each that name two tenants |
| `403 InvalidAccessKeyId` | there is no such key, or not any more |
| `403 SignatureDoesNotMatch` | another secret, or the request was changed on its way |
| `403 RequestTimeTooSkewed` | the client's clock is more than 15 minutes off |
| `400 XAmzContentSHA256Mismatch` | the body is not the one that was signed |
| `503 ServiceUnavailable` | the node cannot check keys now; try again |

### Keys for a person or a job

An access key says which tenant uses it, and not who. A **short-lived key** says both. The
tools get one for a token of your own identity provider, which the tenant's admin has entered
with [`kiseki-admin identity-provider`](../api/cli.md#identity-provider). The rights that this
identity has count then ([`kiseki-admin rights`](../api/cli.md#rights)).

The AWS command line and SDKs do that by themselves when these are set, and again before a
key runs out:

```bash
export AWS_WEB_IDENTITY_TOKEN_FILE=/var/run/secrets/kiseki/token
export AWS_ROLE_ARN=arn:kiseki:iam::<tenant id>:role/identity
export AWS_ENDPOINT_URL_STS=https://node1:9000
export AWS_ENDPOINT_URL_S3=https://node1:9000
export AWS_CA_BUNDLE=ca.pem
```

Whatever gives you the token has to renew the file; Kubernetes does. Without these tools it is
`POST /` with the form fields `Action=AssumeRoleWithWebIdentity`, `Version=2011-06-15`,
`RoleArn`, `RoleSessionName` and `WebIdentityToken`. Every request then has to have the
session token in `x-amz-security-token`, among the signed headers.

- A key lives for 1 h, or for `DurationSeconds` (900 to 43200), and never longer than the
  token that it was made from.
- It ends within 60 s when the tenant's admin removes the provider or the signing key, or ends
  its sessions. The key itself is stored nowhere, so there is no list of them.
- A policy in the call is refused with `501`: rights are set in Kiseki.
- It is made over TLS only.

| Answer | Why |
|---|---|
| `400 InvalidIdentityToken` | the token does not hold, or there is no such tenant or provider. Which of them it is stands in the log of the node |
| `400 PackedPolicyTooLarge` | the token names too many groups. The tenant's admin can name the prefix of those that count (`--group-prefix`) |
| `400 ExpiredToken` | the key has run out |
| `403 InvalidToken` | the session token does not go with the key, or was ended |
| `503 ServiceUnavailable` | the node cannot tell now, or cannot record it; try again |

A server with a single node and no control-plane group has no access keys: over
TLS its clients use certificates.

## Supported Operations

### Bucket Operations

| Operation | S3 API | What ships |
|-----------|--------|-------|
| Create bucket | `PUT /{bucket}` | Makes the namespace (UUIDv5 of the bucket name) with its rights list, for whoever may: on a cluster with TLS that is whom the tenant's admin lets (`kiseki-admin rights set --tenant`). A name that is there already returns 409: `BucketAlreadyOwnedByYou` if it is your tenant's, else `BucketAlreadyExists`. A name follows the rules of AWS: 3 to 63 of `a-z`, `0-9`, `-` and `.`, with a letter or digit at both ends; else `400 InvalidBucketName`. |
| Get, set, delete bucket policy | `GET`, `PUT`, `DELETE /{bucket}?policy` | For whoever has the right `rights` on the bucket. **A policy only narrows what the bucket's list gives, which differs from AWS**: one that was written for AWS may let fewer people in here. What it can say is under [`kiseki-admin rights`](../api/cli.md#rights). A policy that is not understood gets `400 MalformedPolicy` with the reason; so does a bucket without a list, and a policy that would keep you from changing it again, unless you send `x-amz-confirm-remove-self-bucket-access: true`. If it shuts out requests without an identity, the header `x-kiseki-note` says so. None there: `404 NoSuchBucketPolicy`. It counts on every node within 60 s. |
| Delete bucket | `DELETE /{bucket}` | Not built. `501 NotImplemented` for whoever has the right `delete` on the bucket, and nothing is removed. |
| Head bucket | `HEAD /{bucket}` | `200`, `403` if you may not know more of it, or `404` if your tenant has none. |
| List buckets | `GET /` | XML `ListAllMyBucketsResult` with your tenant's buckets that you may know of. |

Every node gives the same answers, also after a restart. `GET /` has the buckets that were
made over S3 since names are kept; `HEAD` also finds older ones. A server of a single
node keeps no names: there `GET /` has those made since it started.

### Object Operations

| Operation | S3 API | What ships |
|-----------|--------|-------|
| Put object | `PUT /{bucket}/{key}` | Single PUT, body limit 5 GiB. A key has at most 4096 bytes (AWS: 1024); a longer one is refused with `KeyTooLongError`. `Content-Type` is stored and returned on GET. |
| Get object | `GET /{bucket}/{key}` | Supports a `Range` header. The gateway reads the whole object, then slices it. |
| Head object | `HEAD /{bucket}/{key}` | Metadata only. The gateway reads the whole object for it. |
| Delete object | `DELETE /{bucket}/{key}` | Deletes the key. |
| List objects | `GET /{bucket}` | S3 XML, version 2 (`list-type=2`, `start-after`, `continuation-token`) and version 1 (`marker`). `prefix`, `delimiter`, `encoding-type=url` and `max-keys` (at most 1000). Keys only: content that an overwrite replaced is not listed. Each page reads all names that start with the prefix. |

### Multipart Upload

| Operation | S3 API | What ships |
|-----------|--------|-------|
| Create multipart upload | `POST /{bucket}/{key}?uploads` | Returns S3 XML. |
| Upload part | `PUT /{bucket}/{key}?partNumber={n}&uploadId={id}` | Supported, for parts of less than 4 GiB. A part that is sent again replaces the one before it. |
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

- `DeleteBucket` (it answers 501 `NotImplemented`, and the bucket stays).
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
(UUIDv5 of the name). A bucket name is there once in the whole cluster and
belongs to the tenant that made it: another tenant that wants the name gets
`409 BucketAlreadyExists`, and otherwise the same answers as for a bucket that
is not there. The NFS export is the namespace `default`, so S3 bucket `default`
and the NFS root show the same objects.

**Specified, not built:** per-tenant bucket scoping, so that two tenants
can each own a bucket with the same name (ADR-014).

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
| IAM users, roles and their policies | Identities are those of the tenant's own provider |
| CORS | Not relevant for HPC/AI workloads |
| Object Lock | A cluster admin sets a retention hold; a HIPAA tag [keeps what is deleted for six years](../admin/key-management.md#what-hipaa-keeps) |
| S3 Select | Out of scope |

Replication configuration and S3 storage classes are also not
implemented: Kiseki manages replication internally and uses affinity
pools.
