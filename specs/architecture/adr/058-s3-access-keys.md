# ADR-058: S3 access keys: who issues them, where they are, and what an S3 request must show

**Status**: Accepted (2026-12-26), now rev 4, after an adversarial review of
rev 1 (1 critical, 5 high; all taken, see "Rev 2" at the end).
**Date**: 2026-12-26.
**Deciders**: Architect.
**Context**: I-Auth5 (every client request is attributed to exactly one
tenant, S3's by its SigV4 access key), I-Auth1, I-Auth6, I-T1, I-T4,
I-A7, D41. GH #117. Row 1 of
`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`.

**Slot check**: no ADR title covers S3 identity. ADR-023 owns the
conformance of the signature check (and is followed here), ADR-042 §3 the
native API's certificate identity, ADR-025 the storage administrator's API.
None says how an access key comes to exist.

**Amendment, 2026-12-26:** an access key names a tenant and no identity, so once ADR-059 is built it does only what a tenant's admin gives to unidentified requests. Keys that carry an identity are ADR-059 D4's.

## Problem

- `S3State::resolve_tenant` has no caller: every S3 request is served as
  the bootstrap tenant. The signature is computed only for a metric label.
- The key store is empty in every shipped server, and nothing can fill it.
- The check itself would refuse real clients and accept what it should not:
  a query parameter without `=` (`?uploads`) is left out of what is signed,
  `x-amz-content-sha256` is never compared with the body, the time is not
  looked at (a recorded request is good for ever), and signed URLs are not
  known.
- On a TLS cluster the listener demands a client certificate, which no
  usual S3 client has, and takes an administrator's or a node's as the
  bootstrap tenant's. An administrator who reads a tenant's objects that way
  goes round I-T4.

## Decisions

### D1. The secret is derived from the tenant's root, not stored

An access key is a record in the control-plane group's state:
`{ id, tenant, issued_ms }`. Its secret is

```text
HKDF-SHA256(ikm = the tenant root (ADR-044 rev 3),
            info = "kiseki/s3-access-key/v1" || tenant (16 bytes) || id)
```

of 30 bytes, written in base64 (40 characters). SigV4 needs the server to
have the secret itself, so a hash of it is not enough. A stored secret would
be in the control-plane log, in its snapshots and in every backup of them;
the derived one is nowhere but in the memory of a node and of the client.

- Not from the system master key: whoever holds only that key could then
  sign as any tenant and have the gateway decrypt for them, against ADR-003
  Rev 2 ("master key compromise alone exposes no DEK") and I-K4. ADR-044
  rev 3 moved the dedup key off the master key for the same reason.
- The root survives rotation of the KEK and of the system key, so access
  keys do too. A crypto-shred destroys it, and the tenant's access keys with
  it.
- A node has the root in its tenant key cache (I-K15), as it needs it for
  the tenant's data. If the root can't be fetched the request answers 503.
- `id` is `KS` and 18 characters of `A-Z2-7` from the system's random source.

### D2. The tenant's admin issues and revokes, nobody else

`ControlService` gets `CreateAccessKey`, `ListAccessKeys` and
`RevokeAccessKey`. All three take the caller's tenant from its certificate
(`OU=tenant-admin`, I-Auth6), not from the request. A cluster admin may not:
with a key it issued it could read the tenant's data without the approval
that I-T4 asks for. `CreateAccessKey` answers with the secret, once.
`kiseki-admin access-key create|list|revoke` calls them.

Both changes are commands of the control-plane group, recorded in the
tenant's audit trail before they are proposed (I-A7, policy change). The
record names the id and never the secret. A tenant holds at most 100 keys,
counted where the command is applied.

The commands are proposed on the leader only (`at_leader`); a fabric
certificate can't forward them (D41). A key outlives the admin certificate
that asked for it: after a tenant-admin certificate is lost, revoke the keys
issued with it too.

### D3. What a request must show

**TLS listener**, in every profile:

| The request has | Served as |
|---|---|
| a signature | judged; the tenant is its key's |
| no signature, a certificate of tenant T | T |
| neither | 403 `AccessDenied` |

**Plaintext listener** (outside production only): no identity can be
established, and none is judged. Every request is the bootstrap tenant's,
signed or not, as before. A quick start with dummy credentials keeps
working.

- "A signature" is any `Authorization` header, whatever its scheme, or any
  of the query names `X-Amz-Algorithm`, `X-Amz-Credential`,
  `X-Amz-Signature`, `AWSAccessKeyId`, `Signature`. Two at once: 400.
- A signature that is there is always judged. One that fails is refused
  (403 `InvalidAccessKeyId`, `SignatureDoesNotMatch`,
  `RequestTimeTooSkewed`; 400 for one that can't be read) and never falls
  back to the certificate. Refusals are logged and counted; they are no
  I-A7 events (`theorem.md` (A)).
- A signature whose key belongs to another tenant than the certificate is
  refused.
- A certificate that names a node, a keyserver or an administrator names no
  tenant: without a signature the request is refused (I-T4, D41). One with
  several tenant SANs, or one not in canonical form, fails the handshake.
- The certificate becomes optional on **S3's own** listener configuration.
  One that is presented must verify and must not be revoked. NFS and pNFS
  keep the mandatory certificate.
- Under the production profile a node without TLS refuses to start. Today
  only a cluster of several nodes does (D39a); a single one would serve S3 in
  plaintext to anybody.
- "TLS" is this connection's, never what `X-Forwarded-Proto` says. A redirect
  of such a request is to `https`.
- A connection can last longer than the certificate it was opened with. From
  the certificate's expiry on it names nobody. A revocation counts at the next
  handshake, and the list is read when the server starts.
- Anybody can connect now, so a client has 10 s for its handshake and 30 s for
  the head of each request, and a metric has no label that a client can choose.

**Order of checks.** The outermost layer establishes the identity from the
request head alone, before any body byte is read and before any other layer
(the read token's among them). Then the body's hash or chunk chain is
checked; nothing is stored before the last chunk signature has verified.

I-Auth5 is amended to say that S3 also takes the canonical SAN.

### D4. The signature check

Per AWS Signature Version 4 for S3 (ADR-023's rule: the published vectors):

- Path as sent. Query parsed as the handlers parse it, encoded by AWS's rule,
  sorted by name and then value, with `=` for a parameter that has none.
  A `+` in the query is refused in a signed request: the handlers read a
  space, a signer means `%2B` or `%20`.
- Header values trimmed, runs of spaces made one. A header that is named as
  signed and is absent, there twice, or not ASCII, is refused. (AWS joins two
  with a comma; the handlers read the first only.)
  Without a `Host` header (HTTP/2) the `:authority` is the host.
- `host` and every `x-amz-*` header of the request must be signed.
- Service `s3`, any region, scope date equal to the date of the request time.
- In a header signature the request time is within 15 minutes of the node's
  clock, so the check rests on that clock.
- `x-amz-content-sha256` is required in a header signature. Accepted: a
  hash, compared with the body (400 `XAmzContentSHA256Mismatch`);
  `UNSIGNED-PAYLOAD`; `STREAMING-UNSIGNED-PAYLOAD-TRAILER`;
  `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` and `-TRAILER`, with the whole chain
  of chunk signatures, the final chunk and the trailer checked. Anything
  else is refused.
- A signed URL is valid from `X-Amz-Date` (at most 15 minutes ahead) for
  `X-Amz-Expires` seconds, 1 s to 7 days. Its payload hash is
  `UNSIGNED-PAYLOAD`, and its canonical query leaves out `X-Amz-Signature`.
  ADR-014 had signed URLs planned for "after core is stable"; its table is
  amended.
- Signature Versions 2 and 4A are refused.
- A signed URL can carry an `x-amz-` header in its query. Those that say
  something about the request and are not known are refused (501), and are not
  ignored: `x-amz-copy-source` there makes a copy of a PUT.
- A signed request is not redirected to the leader (ADR-008 rev 2's 307): the
  host is signed, so the signature would not hold there. The node forwards
  the append itself, as it does today; if it can't, the answer is 503.

### D5. A revoked key stops

A key is looked up in the node's applied control-plane state. That state may
be at most 60 s old (`ACCESS_KEY_STATE_MAX_AGE`); an older one answers 503.
A node that hears the leader has a revocation as soon as it applies it, and
a node that is cut off stops within the 60 s. This is a node's own copy with
a bounded age, as a revocation list is, and no authentication server on the
data path (I-Auth1); the price is that signed requests stop when the control
plane has had no majority for 60 s.

- The key is looked up again after the body was read and before anything is
  stored, so a slow upload doesn't outlive its key.
- A key that is not found is asked for once more after a confirmation made
  now, so that a new key works at once on every node. Those confirmations
  are shared, at most one per second and node.

### D6. The tenant goes with the request

Every S3 handler passes the tenant of D3 where it passed the bootstrap
tenant, and the gateway judges it:

- **Multipart.** The four operations of `GatewayOps` take the tenant and the
  namespace. A start needs the tenant's own namespace; the others need an
  upload of that tenant in that namespace, else 404 `NoSuchUpload`. This
  decides D35 (upload ownership is the gateway's) and comes first, since the
  native API has the hole today.
- **Buckets.** A bucket name is one namespace for the whole cluster, as
  today. A node keeps with each bucket that it saw made whose it is; HEAD and
  DELETE of a foreign bucket answer as for an absent one. `PUT` of a bucket: the tenant's own
  answers as today, another tenant's 409 `BucketAlreadyExists`, which tells
  that the name is taken.
- **ListBuckets** answers the tenant's buckets that this node saw made. The
  control plane keeps no bucket names (owed, as before).
- **Since ADR-059 step 3** the control plane keeps them, sealed, and no node has a map
  of its own. HEAD and ListBuckets answer the same on each node and after a restart,
  `PUT` of a bucket that is there is 409 on each (`BucketAlreadyOwnedByYou` to whoever
  may know of it, else `BucketAlreadyExists`), and DELETE is 501 (ADR-059 D6).
- **An object by its id**: a foreign id answers as an absent one in every
  handler.

### Without a control-plane group

A server without one has no access keys: over TLS a signature is answered
`InvalidAccessKeyId`, and a request needs a tenant's certificate.

## Not decided here

- Temporary credentials (STS), policies per key, anonymous buckets: none.
- Which tenant NFS serves (still the bootstrap tenant only).

## Order

1. D6's multipart rule, for the native API too.
2. D4: the check, against the published vectors. No behaviour changes.
3. D1, D2: records, calls, command.
4. D3, D5 and the rest of D6. Until this step nothing on the data path asks
   for a key.

## Rev 2 (2026-12-26), from the review of rev 1

- The secret came from the system master key; now from the tenant root.
- D6 thought that passing the tenant on is enough. The multipart operations
  dropped it, and buckets had no owner that a handler could ask for.
- Outside production an unsigned request over TLS was the bootstrap
  tenant's. That is now so on a plaintext listener only.
- New: which listener changes, the order of checks, what counts as a
  signature, the rules for signed URLs, the second look at the key.
- Rev 1 took it for given that production always has TLS. A single node
  does not have to today.
- D5's bound was 5 s, borrowed from a check whose bound differs per
  namespace.

## Rev 3 (2026-12-26), from the review of the check

- D4: a signed header that is there twice; `x-amz-` parameters in a query; no
  redirect of a signed request.

## Rev 4 (2026-12-26), from building D3, D5 and D6

- D6: HEAD and DELETE of a bucket don't ask the gateway. The gateway only knows
  namespaces, and one stays after its bucket was deleted, so it would answer
  that a deleted bucket is there. What a node saw made has the owner now.
- D5: a key that is not found is refused only after a confirmation that
  succeeded. Without one the answer is 503: the key may be new.
