# Security Model

What Kiseki protects, from whom, and what it does not. How to set it up is on the pages
[certificates](../install/certificates.md), [authentication](authentication.md) and
[identities and rights](identities-and-rights.md).

## What you can rely on, and when

All of this needs a cluster with TLS and the `production` profile, which is the default and does
not start without TLS.

| Somebody who has | Gets |
|---|---|
| the disks of storage nodes | nothing that can be read: content, names and attributes are encrypted |
| the disks of storage nodes **and of the keyservers** | **everything**, except the data of tenants with [a key of their own](tenants-own-key.md) |
| a recording of the network | nothing that can be read, also not later with a quantum computer |
| another tenant's credentials | nothing of yours. Your bucket answers as one that is not there |
| a credential of your tenant without an identity | what your lists give [`anyone`](identities-and-rights.md) |
| a cluster admin's certificate | sizes, numbers and ids, not content or names. But they can destroy your key with a second admin, if you do not object within 24 hours |
| **root on a storage node** | the keys and the data of every tenant that the node serves while they look |
| the cluster's certificate authority | everything: they can make themselves a node |

So whoever runs the storage nodes is trusted with the data that goes through them. Encryption
protects from stolen and discarded disks, from the network, from other tenants, and from an
admin who has only the admin's certificate. It does not protect from somebody who has taken over
a running node.

## Encryption at rest

Each chunk of content, and each entry of the log with names and attributes, is encrypted
with AES-256-GCM before it is stored. Its key comes from two secrets, the system's master key and
one that only the tenant's key opens. Neither is enough alone.
See [Keys](keys.md) and the [Encryption model](../architecture/encryption.md).

**What can be seen without a key**, by whoever reads the disks:

- how long each piece of content is, and each entry of the log;
- which tenant has how many objects, when they were written, and which object uses which chunk;
- which chunks of one tenant are equal to each other, and when a name in a bucket is used again.
  Never what the content or the name is;
- tenants' ids, the names of organizations, and the ids of buckets. Names of buckets are encrypted, but an
  id is made from the name, so whoever guesses a name can check whether it is there.

Two tenants never share a chunk, and nobody can find out from a chunk's id whether another tenant has the
same content. If a tenant has its data compressed, the stored length says something about the content: whoever can put text
of their own into the same object as a secret, and sees lengths, can learn about the secret. So
compression is off by default, and never on where HIPAA applies.

## Encryption in transit

| Connection | Protection |
|---|---|
| Between storage nodes, and to the keyservers | TLS with certificates on both sides; each has to have the role for it |
| S3 | TLS. The client shows a signature or a certificate |
| NFS | TLS with certificates on both sides |
| Mounts and the native API | TLS with certificates on both sides |
| To a tenant's Vault | HTTPS. The node shows its certificate |
| Sealed link, where you turn it on | **No TLS.** Only content that is encrypted already goes over it, see [settings](../reference/settings.md#sealed-link) |
| Metrics and admin HTTP (port 9090) | **No TLS.** `/admin` asks for a token, `/metrics` and `/health` for nothing. Metrics name tenants by their ids. Keep this port on the management network |

A cluster without certificates encrypts nothing on the network and asks nobody who they are.
It runs only under the `dev` and `test` profiles.

### Post-quantum posture

TLS connections use the hybrid key exchange `X25519MLKEM768` where the other side can, and every
part of Kiseki can. So a recording of today cannot be decrypted with a quantum computer later.
Certificates are signed in the classical way: a forged signature in the future does not open a
connection of the past. AES-256 and SHA-256 need no change.

## Who sees the content

- **The storage node that a client talks to.** It decrypts for S3, NFS and mounts, and encrypts what
  comes from them.
- **The client**, and everybody who controls the machine that it runs on. A mount is one identity
  for all who reach it.
- Nobody else. Other nodes, and everything on a disk, have it encrypted.

### Native client encryption

For reads there is a second way, in which the node does not open the content: the client gets the
sealed pieces of an object that it may read, with the key of each piece, and decrypts them itself
([`kiseki-client get --decrypt-here`](../reference/cli.md#get)). It never gets the tenant's key.

It is off until two admins turn it on for a bucket
([`kiseki-admin client-keys`](../reference/cli.md#client-keys)): the tenant's admin accepts what it
costs, and after that a cluster admin turns it on. It is refused, and ends, where HIPAA applies to the
tenant or any of its buckets, and for a tenant with a key of its own.

What you give up:

- **A client that keeps the key of a chunk can open that chunk wherever it finds it stored**, also after
  its right was withdrawn, after the mode was turned off, and after the tenant was shredded,
  until the chunk is sealed again under a new system key or is gone.
- With a [sealed link](../reference/settings.md#sealed-link) whoever recorded it can open a chunk
  in their recording as soon as they get its key, whatever became of the chunk.
- Each such read is in the operation records, as `read-sealed`. After a shred these records no longer
  say who it was: export them before.

## Keys in the memory of a node

A storage node has the master key and the keys of the tenants that it serves in its memory.

- They are locked in memory and left out of core dumps. Under `production` a node that cannot do
  that does not start.
- No other program of the same user can attach to the server or read its memory. **Root can.**
- The server watches itself every five seconds for signs of it, and records what it sees. It goes on
  serving, and changes no key. See [how keys are protected](keys.md#how-keys-are-protected-in-memory).
- There is no filter of system calls (seccomp).

A cached tenant key lives for 60 s (`KISEKI_TENANT_KEY_TTL_SECS`, at most 300). For so long a
node goes on after the key was destroyed.

## What is recorded

What is done with a tenant's data, with keys, with rights and by admins is in an audit log that is
replicated like the data. See [Audit records](audit.md).

## Attacks and what stands against them

| Attack | What stands against it | What remains |
|---|---|---|
| A machine poses as a storage node | Each node needs a certificate with the role `fabric` and its own name, and has to be in the cluster's list | Who has the certificate authority can make one |
| A client poses as another tenant | The tenant is the one in the certificate, or the one of the access key. A request that names another is refused | |
| A client poses as somebody else of its tenant | Identities come from a token of the tenant's provider, or a Kerberos ticket. User numbers that a client sends are not believed | Without a token all are `anyone` |
| A request is sent again | S3 signatures count for 15 minutes, for the same request only | Within that time a recorded plaintext request could be repeated; TLS prevents the recording |
| Content is changed on a disk or on its way | AES-GCM and TLS notice it. A part with a wrong checksum is rebuilt from the others | |
| An admin denies what they did | Settings, holds, keys and access to what is a tenant's are recorded with the name in the certificate | Give each person a certificate with a name of their own |
| A cluster admin looks at a tenant's data | They need an [access request](../reference/cli.md#access) that the tenant approves, and that ends | Who has root on a node needs none |
| One tenant uses up the cluster | [Quotas](../reference/cli.md#quota) for bytes and operations, once somebody sets them | Without one there is no limit. gRPC ports have no limit on connections |
| Somebody takes a compute node | A mount's cache on disk is sealed with a key in the mount's memory | Whoever controls the machine has what its users have |
| A stolen certificate | A [revocation list](authentication.md#revoking-a-certificate), at the next restart of each server | Clients have no list: they trust a revoked node until they get a new CA |

## FIPS

The released programs are **not** FIPS builds. You can [build them yourself](../develop/build-and-test.md#a-fips-build)
with the feature `fips`. CI tests that build. Each program then

- links the FIPS module of AWS-LC in the place of AWS-LC, and does not start if the module's tests of itself fail;
- offers only algorithms that FIPS approves over TLS, and does not start if it was built without that;
- names chunks with SHA-256 in the place of BLAKE3, and does not start with `KISEKI_CHUNK_HASH=blake3`. So a cluster that
  has stored data with the normal build stays with the normal build, unless it had `KISEKI_CHUNK_HASH=sha256` from the start.
  Each node has on record what its chunks are named with, and does not start with anything else;
- takes no Kerberos ticket with SHA-1. The KDC has to give out `aes256-cts-hmac-sha384-192` or `aes128-cts-hmac-sha256-128`, for the service and for the session.

**This is no claim that Kiseki complies with FIPS 140-3:**

- **The encryption of what is stored.** FIPS approves AES-GCM only if the module draws the nonce itself. It does so for keys that are wrapped.
  For the content of files and for names Kiseki derives the key and the nonce together, for instance those of a chunk from its content, so that
  the same content is stored once. No key and nonce are used for two contents, but
  the [policy of the module](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5596) does not count that as approved.
- **The platform.** The module (certificate 5596) was tested as version 4.0.0 on Amazon Linux 2023 and three processors. Kiseki links
  a later 4.x, and you run it on something else.
- **The rest.** Nobody has audited Kiseki for it. S3 takes SHA-1 as a checksum of an upload, which protects nothing.
  The client's cache on disk makes its own nonces too, and the [C and Python libraries](../clients/python-and-c.md) do not check the module when they start.

If you need no certificate, the normal build is the better one: the same AES-256-GCM, faster hashing, and
corrections of AWS-LC arrive sooner.

## What has been proven

That nobody without a tenant's key learns more than the list above follows, in a proof that a
computer checked, from a list of rules. What that proof assumes:

- that the code keeps the rules. Some of them are checked in the code itself, others by tests;
- that the cryptography is as good as its textbook model, and that no nonce is used twice;
- that nobody measures time: how long an answer takes is not covered;
- that NFS is not run without TLS.

It does not speak of what a program was given and keeps, of backups that were made before a key was
destroyed, or of what stays on a medium after it was overwritten. See
[Formal verification](../architecture/formal-verification.md) and the
[theorem](../architecture/theorem.md).
