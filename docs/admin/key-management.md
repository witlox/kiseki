# Key Management

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

> **Key hierarchy.** Chunks and delta payloads are sealed under ADR-003 Rev 2 (GH #332,
> 2026-12-16; [Encryption](../architecture/encryption.md)): a DEK derives from the system
> master key *and* an object secret stored only wrapped under the tenant KEK, and dedup is per
> tenant. The key-hierarchy and key-manager sections below were re-checked against the code on
> 2026-12-16; the rotation and re-encryption sections were not.

Kiseki uses a two-layer encryption model where system-level encryption
protects data at rest and tenant-level key wrapping controls access.
This page covers operational aspects of key management: rotation,
re-encryption, crypto-shred, and external KMS integration. Each section
says what ships today and marks the rest **specified, not built**.
The confidentiality guarantees the design is meant to meet are stated in
[the theorem](../architecture/theorem.md).

---

## Encryption model

Kiseki implements Model (C) from ADR-002: single data encryption pass
at the system layer, with tenant access via key wrapping. No double
encryption.

```
Plaintext chunk
  |
  v
System DEK (AES-256-GCM)  -->  Ciphertext (stored on disk)
  |
  v
System KEK (wraps DEK derivation material)
  |
  v
Tenant KEK (wraps system DEK derivation parameters per tenant)
```

### System keys

- **System DEK**: Per-object symmetric key derived locally on each
  storage node via HKDF-SHA256 (ADR-003 Rev 2). Never stored, never
  transmitted. Two stages:
  `sys_key = HKDF(master_key[epoch], object_id, "kiseki-object-sys-v2")`,
  then `DEK = HKDF(sys_key ‖ object_secret, object_id,
  "kiseki-object-dek-v2")`. A chunk's object id is its chunk id and its
  secret a keyed hash of its plaintext; a delta payload's are random.
  The master key alone derives no DEK.
- **Object secret**: Stored only wrapped under the tenant KEK: on each
  chunk reference (`ChunkRef.wrapped_secret`, 68 bytes) and in each
  sealed delta payload. A reference without one is refused.
- **System master key**: Per-epoch master key, held by the
  `kiseki-keyserver` Raft group (see
  [System key manager](#system-key-manager)). Each storage node holds
  every epoch the keyserver retains, in memory: the current one seals,
  every held one opens (#358, I-K6). See [System key rotation](#system-key-rotation).
- **System KEK**: Wraps system master keys. **Ships:** each node's
  persisted key entries are AES-GCM-wrapped under a per-node identity
  key (SPIFFE, then mTLS, then a file fallback). A cluster-admin-managed
  system KEK is the ADR-007 design.

### Tenant keys

- **Tenant KEK**: Key wrapping key managed by the tenant's chosen KMS
  backend. Wraps every object secret and the tenant root. Destroying the
  tenant KEK = crypto-shred (data becomes unreadable). **Ships:** the
  Internal mode (ADR-028) only. Each tenant's KEK epochs and its root,
  wrapped under the newest KEK, live in the keyserver's tenant key group
  and are created on a tenant's first write (`EnsureTenantKeys`). They
  are delivered to storage-node (`fabric`) certificates only. A storage
  node caches them for `KISEKI_TENANT_KEY_TTL_SECS` (default 60, clamped
  to 5-300 s, I-K15), and cached plaintext never outlives that entry.
  Without tenant keys a node refuses the tenant's reads and writes. One
  server process holds every tenant's keys it serves; I-O3 allows that on
  condition that the cache is locked in memory and kept out of core dumps
  (D26c).
- **Tenant root**: Per tenant, never leaves the keyserver unwrapped
  except into a storage node's cache. The tenant's dedup key and chunk
  secret scope derive from it, so chunk ids are tenant-scoped.
- **No Tenant DEK**: Model (C) does not double-encrypt. The tenant
  layer is key-wrapping, not data-encryption.

### Invariants

- I-K1: No plaintext chunk is ever persisted to storage.
- I-K2: No plaintext payload is ever sent on the wire.
- I-K7: Authenticated encryption (AES-256-GCM) everywhere.
- I-K8: Keys are never logged, printed, transmitted in the clear, or
  stored in configuration files.

---

## System key manager

### What ships

`kiseki-keyserver` runs two Raft groups on one multiplexed Raft port:
the system key group (master key epochs) and the tenant key group
(Internal-mode KEKs and roots). Storage nodes reach it over mTLS with
their `fabric` certificate (`KISEKI_KEYSERVER_ADDRS`, see
[Environment](../api/environment.md)). A node without its master key
is not ready and refuses data; one that loses the keyserver later keeps
its master key in memory, but loses each tenant once that tenant's
keys expire from its cache.

Separately, every `kiseki-server` still runs a key manager in-process
(`runtime.rs`). It does not seal or open data:

- With `KISEKI_DATA_DIR` set: a fjall store at
  `$KISEKI_DATA_DIR/keys/epochs/`, entries wrapped under the node's
  identity key (boot log: `key manager: persistent (fjall) ready`).
- Without it: an ephemeral store in a process-scoped temp directory
  (`key manager: in-memory (ephemeral) ready`) — lost on restart.

The store is **per node and not Raft-replicated**, and no command shows it
(`kiseki-admin keys status` shows the keyserver's epochs that the node
holds). The server's own comment describes it
as "bootstrapped with a fixed key; production requires the Raft-backed
OpenRaftKeyStore" (`runtime.rs`); whether that key is a constant has not
been traced. Recorded as #5 in
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

The key manager is also exposed as the `KeyManagerService` gRPC service
on the data port.

### Specified, not built (ADR-007, I-K12)

A dedicated HA system key manager on 3-5 nodes, separate from storage
nodes, backed by its own Raft group and at least as available as the
log, because its unavailability blocks all chunk writes:

```
system key manager:
  Stores: master_key per epoch (Raft-replicated)
  Serves: master_key to authenticated kiseki-server processes (mTLS)
  Never sees: individual chunk_ids or per-chunk operations

kiseki-server:
  Caches: master_key (mlock'd, MADV_DONTDUMP)
  Derives: DEK = HKDF(HKDF(master_key, id) ‖ object_secret, id) -- locally
  Never sends: chunk_ids to the key manager
```

This design prevents the key manager from building an index of all
chunk IDs, which would leak per-tenant access patterns. A Raft-backed
key store exists in the crate (`kiseki-keymanager/src/raft_store.rs`)
but the server does not use it.

---

## Key rotation

### System key rotation

**What ships (re-checked 2026-12-16, #358):**

- The keyserver's `RotateSystemKey` cuts a new epoch in its Raft group
  and keeps the old ones. A cluster admin (a certificate with `OU=admin`)
  calls it, with a reason (2026-12-26):

  ```bash
  kiseki-admin keys rotate --reason "quarterly rotation" \
    --keyserver ks1:9400,ks2:9400,ks3:9400 \
    --ca ca.pem --cert admin.pem --key admin.key
  ```

  A certificate with a SPIFFE URI (a node's, a keyserver's, a tenant's) is
  refused whatever its OU, and so is one without a common name.
  One rotation runs at a time.
- Each rotation is recorded in the storage cluster's audit log before it
  runs; see [Audit records](#audit-records-of-key-operations).
- `POST /admin/keys/rotate` on a storage node answers 501 (2026-12-22).
  It used to rotate the node's in-process key store, which seals and opens
  no data, and recorded nothing (#367).
- Each storage node asks the keyserver for its epochs every
  `KISEKI_MASTER_KEY_POLL_SECS` (default 30). A new current epoch seals
  from then on, and every retained epoch keeps opening, live and after
  a restart. Native tokens rotate with a grace window
  (`KISEKI_MASTER_KEY_ROTATION_GRACE_MS`), and pNFS layouts are recalled
  and re-minted under the new MAC key. An epoch the keyserver no longer
  retains is dropped (explicit cutover). If the keyserver is unreachable,
  the node keeps the keys it holds.
- Only the leader of the keyservers says which epoch is current, and only
  while it reaches a majority of them. So a storage node that starts while
  most keyservers are down stays not ready. One that runs keeps its master
  keys, but loses the tenants' keys after `KISEKI_TENANT_KEY_TTL_SECS`.
- A node never goes back to an earlier epoch. It keeps the latest one that it
  sealed under in `latest-key-epoch` in its data directory, with a value that
  tells which key that was and does not give the key away. If the keyservers
  were restored from a backup that is older, nodes refuse their answer and log
  it, and one that restarts stays not ready: restore a newer backup. **Do not
  rotate a key group that was restored from an older backup.** It makes another
  key under a number that was used before. Nodes that had the first one refuse
  the second. A node that never had it (a new or wiped one, one that was down
  during the first rotation, one with a full disk that restarts) cannot tell,
  and seals under the second: the two sides cannot open each other's data. Do
  not delete the file: what was sealed under the lost epoch cannot be read
  without its key.
- A running node whose own disk is full when the key is rotated opens what is
  sealed under the new epoch, and goes on sealing under the old one until the
  disk takes the new one. A node that starts for the first time after the
  upgrade, or after a rotation, needs room on its disk to become ready.
- Upgrade the keyservers before the storage nodes: an older keyserver answers
  without being the leader, and does not say which keys it has.
- `kiseki-admin keys status`, and the metrics `kiseki_master_key_epoch` and
  `kiseki_master_key_epochs_held`, show what a node holds.
- A rotation leaves old data under its old epoch. A cluster admin can have the
  chunks sealed again, see below. An old key itself cannot be destroyed yet
  (#365).

**Specified** — system key rotation creates a new epoch with a new
master key:

1. Cluster admin initiates rotation via `RotateSystemKey()`.
2. The key manager generates a new master key and assigns a new epoch.
3. Storage nodes are notified and fetch the new master key.
4. New writes use the new epoch. Old data retains its epoch.
5. Two epochs coexist during the rotation window (I-K6).

Old master keys are retained until all data encrypted under them has
been re-encrypted or deleted.

#### Retiring old epochs

```bash
kiseki-admin keys retire --up-to 3 --reason "quarterly rotation" \
  --keyserver ks1:9400,ks2:9400,ks3:9400 \
  --ca ca.pem --cert admin.pem --key admin.key
```

The storage nodes hear of it with their next poll of the keyserver. The leader
of each shard then seals the chunks of the shard's objects again, under the
current epoch, on every node that has a part of them. Clients go on reading and
writing.

- **It needs every node.** While one node that has not been evicted is away, or
  has not got the current key yet, nothing is sealed again: it could not read the
  result. Bring it back, or [evict it](cluster-management.md#forcing-a-dead-node-out).
- An old part is removed when the new ones are on the disks of all holders, the
  grace period of the chunks is over (`KISEKI_CHUNK_RECLAIM_GRACE_S`) and no write
  from before can come any more. Until then a chunk takes twice its room.
- `kiseki_chunks_sealed_again_total` says how far it is, and
  `kiseki_chunks_under_retiring_keys` what had to be left, or at least 1 while a
  node is not through. The log of
  that node says why: `retiring old system keys`.
- **Small objects and the shards' logs** follow on each node for its own copy.
  What a log has under the old key leaves it when every node of the shard has
  taken it over and no read pin needs it. Then the node seals its small objects
  again. `kiseki_logs_with_retiring_keys` and
  `kiseki_small_objects_under_retiring_keys` say what is left there, and
  `kiseki_small_objects_sealed_again_total` what was done. A small object that
  was deleted counts until its bytes are freed.
- What belongs to a **crypto-shredded tenant** stays as it is and holds nothing up:
  nobody can read it, with or without the old key.
- A node whose system disk has less than a twentieth free does not begin with its
  logs, since that takes a snapshot of each. The log says so.
- A server alone keeps its log for ever, so `kiseki_logs_with_retiring_keys`
  stays at 1 there.
- **How far it is:** `kiseki-admin keys status`, sent to any storage node, says who
  asked for it, what each node still has under the old keys, and since when nobody
  has anything. Each node counts what is on its disks, at least once an hour, also
  on a device that is away and parts of uploads that are not complete. `not known`
  stands for a node that has not told for two days, or could not count everything;
  its log says why.
- The nodes must have nothing for `KISEKI_KEYSERVER_RETIRED_KEEP_DAYS` (7 days, at
  least 3 under `production`) in a row. One that finds something begins the days
  anew, and so do two days without a word. A restart of a node does not, nor does one
  that cannot be reached for less than two days. While the nodes say nothing, the
  days stand still.
- **Upgrade all nodes and keyservers before you retire a key.** A node of an older
  version cannot follow the control plane's log beyond the first count, and an
  older keyserver not the key group's.
- Files of a shard that a node does not have any more are deleted if they come from
  a split that was given up. Others count as `closed shards` and stay; the node's
  log names them.
- **Not covered yet** (#365): chunks in slabs. And the old keys are not destroyed at
  the end yet: the keyserver keeps them, and **a backup of the keyservers stays as
  valuable as before**.
- An export or a backup that has data in it is not sealed again.
- `--cancel ID`, with the id that `--up-to` printed, stops it. The nodes' logs and
  the audit log have the id too, and so has the answer if you ask for the same
  again. What was sealed again stays so.
- A node of whose devices less than a twentieth is free takes no new parts. All
  chunks that it has a part of wait until it has room. The log names it.
- While nothing can be done of what is left, a node looks again after a pause that
  gets longer each time, up to an hour. So after you have removed the obstacle it
  can take that long before it goes on.
- Upgrade all keyservers before the first `keys retire`: an older one does not
  know this entry of their log.

### Tenant key rotation

Tenant key rotation creates a new epoch for the tenant's KEK:

1. Tenant admin initiates rotation via `RotateTenantKey(tenant)`.
2. The tenant KMS generates or rotates the key (provider-specific).
3. New envelope wrappings use the new epoch.
4. Old wrapped material remains valid until background re-wrapping
   completes.

Tenant key rotation is **specified, not built**: no shipped tenant KMS
provider is constructed outside tests (see
[External KMS providers](#external-kms-providers-adr-028)).

### Background re-encryption (specified, not wired)

A background monitor detects envelopes wrapped under old epochs and
schedules re-wrapping. The rewrap worker:

1. Reads envelopes with old-epoch tenant wrapping.
2. Unwraps with old KEK.
3. Re-wraps with current KEK.
4. Writes the updated envelope.

For providers that support server-side rewrap (e.g., Vault Transit),
the rewrap operation never exposes plaintext derivation material to the
storage node.

---

### Audit records of key operations

The keyserver commits a record to the storage cluster's audit log
**before** it rotates the system key, shreds a tenant or takes a break-glass
step, and the outcome after (I-A7). If the first record cannot be
committed, the operation is refused with `UNAVAILABLE`. A tenant's
objection to a break-glass shred is the exception: it takes effect whether
or not it can be recorded, and its record follows.

- Set `KISEKI_KEYSERVER_AUDIT_ADDRS` to the management address of every
  storage node that votes in the cluster's Raft groups: `KISEKI_MGMT_ADDR`
  where one is set, otherwise the data port. Only the audit group's leader
  accepts a record, and the keyserver tries the addresses in turn. Under
  the production profile the keyserver does not start without it.
- A shred is refused while the storage cluster's audit group has no
  quorum. Handing out keys needs no record, so storage nodes can still
  start.
- If the outcome cannot be recorded, the keyserver logs an error and the
  audit log shows the request with no outcome. A keyserver that stops
  between the two records leaves the same trace, without the log line, so
  a request with no outcome says nothing about whether the operation ran.
- An operation carries on after its caller disconnects or times out. Look
  in the audit log before repeating it.
- One rotation runs at a time; a second is refused with `ALREADY_EXISTS`,
  whoever asks.
- Each caller has one shred step in progress at a time; a second is refused
  with `RESOURCE_EXHAUSTED` until the first is recorded. A tenant's
  objection is not held up by its other operations.
- An objection has no `requested` record. If its record cannot be
  committed, only the keyserver's log shows it.
- Update `KISEKI_KEYSERVER_AUDIT_ADDRS` when the cluster's voters change.
- **Upgrade the storage nodes before the keyservers.** An older storage
  node refuses a keyserver's records, and every rotation and shred with
  them.
- **No shred until every keyserver and `kiseki-admin` is upgraded** to a version
  that checks retention holds (2026-12-29). An older keyserver shreds without
  asking and ignores `--without-hold-check`, and an older member of the key
  group cannot apply a proposal with it.
- A tenant's shreds are in that tenant's trail. System key rotations are
  in the system trail.

### S3 access keys

A tenant's admin makes and revokes S3 access keys with
[`kiseki-admin access-key`](../api/cli.md#access-key)
([ADR-058](../decisions/adr/058-s3-access-keys.md)). Over TLS S3 takes
such a key or a tenant's certificate
([S3 API](../guide/s3-api.md#authentication)). The control plane keeps a key's id and tenant, never its secret, which is
derived from the tenant's root key and the id. So after a shred of the
tenant its access keys stop working as soon as a node drops the root key from
memory (`KISEKI_TENANT_KEY_TTL_SECS`, 60 s by default and 300 s at most), though `list` still shows them, and a
lost secret can't be shown again: make a new key and
revoke the old one. Each change is recorded in the tenant's audit trail before
it is made.

## Crypto-shred

Crypto-shred is the specified authoritative deletion mechanism in
Kiseki: destroying the tenant KEK renders all tenant data unreadable.

> **Warning — crypto-shred is not built end to end.** For an Internal-mode
> tenant the keyserver is the KMS: the tenant's admin destroys its keys with
> `kiseki-admin keys shred`, a cluster admin with `kiseki-admin keys
> break-glass` (D26a).
> The destroyed key is not erased from the keyserver's disk (#362).
> For keys in a KMS of the tenant's own, destroy them there. Treat cache wipe and
> gateway decrypt-cache invalidation as unverified
> ([`2026-12-13-comments-that-claim-wiring-that-does-not-exist.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-comments-that-claim-wiring-that-does-not-exist.md) §1).

Retention holds block GC (I-C2b, ADR-051): a node does not free a chunk
that is under a hold.

### Process (specified)

1. Tenant admin initiates via `CryptoShred(tenant)`.
2. The tenant KMS destroys the KEK (provider-specific: Vault key
   deletion, AWS KMS key scheduling).
3. All cached key material for the tenant is invalidated across the
   cluster.
4. Native clients detect the shred via key health checks (default every
   30 seconds) and wipe their caches (I-CC12).

### What happens after crypto-shred (specified)

- **Data is semantically deleted**: No component can decrypt the tenant's
  data because the KEK is destroyed.
- **Ciphertext remains on disk**: Physical GC runs separately when chunk
  refcount = 0 AND no retention hold is active (I-C2b).
- **Audit trail preserved**: the keyserver records each shred in the
  storage cluster's replicated audit log, in the tenant's trail.

### Ordering requirement (specified)

If retention holds are needed, they must be set before crypto-shred:

```
Set retention hold -> Crypto-shred -> Hold expires -> GC eligible
```

This prevents a race between crypto-shred and GC (I-C2b).

### Detection latency

Crypto-shred detection is bounded by:
the larger of `key_health_interval` and `max_disconnect_seconds`. A
connected client learns of it within the interval (30 s); one that is cut
off drops its cache when it has had no answer for the latter (300 s).

Default key health check interval: 30 seconds. Configurable per tenant
within [5s, 300s], default 60s (I-K15).

### Operator CLI: `kiseki-admin keys shred`

```
kiseki-admin keys shred <tenant-id> [--yes] [--without-hold-check --reason TEXT]
```

It calls the keyserver's `ShredTenantKeys` with the tenant admin's own
certificate (the tenant SAN plus `OU=tenant-admin`; a workload certificate
of the tenant is refused, D26a-ii), and asks for the tenant id again unless
`--yes`. It cannot be undone. `POST /admin/keys/shred` on a node answers
501.

**What has to be retained keeps the keys** (ADR-010). Before it destroys them
the keyserver asks the storage cluster about the tenant's namespaces. A HIPAA,
GDPR or revFADP tag, of the namespace or of the tenant, says that the data has
to be retained. If such a namespace is under no retention hold, the shred is
refused, and the message names one of them.

- A cluster admin sets the hold: `kiseki-admin retention-hold set <hold-id>
  bucket <bucket>|tenant <tenant-id> --reason TEXT`. With it the shred goes
  through, and the hold keeps the unreadable data on disk until `retention-hold
  release <hold-id>`.
- `--without-hold-check --reason TEXT` shreds all the same. Both are in the
  tenant's audit trail.
- The keyserver asks the nodes in `KISEKI_KEYSERVER_AUDIT_ADDRS`, with its
  certificate for the audit log. If none answers, if the cluster has no
  namespace of the tenant, or if no node is set (test and dev profiles), the
  shred is refused unless it is told to go without the check. The answer of a
  node that runs on its own counts only if it is the only one that is set. The
  keyserver's log says which node said what.
- No hold is made automatically from a tag yet: set it by hand.

A cluster admin uses the break-glass RPCs `ProposeTenantShred` /
`ApproveTenantShred` / `ExecuteTenantShred` on `TenantKeyStoreService`
(D26a). They are reachable
through `kiseki-admin keys break-glass propose|approve|respond|execute`,
each run with the caller's own mTLS certificate (see
[CLI](../api/cli.md)). The check above applies to them too. Going without it is
part of the proposal, and who approves or acknowledges it has to say
`--without-hold-check` as well. `propose` says at once if the shred would be
refused as things are. A request can be run for 30 days after its window. For keys held in the tenant's own KMS, Kiseki cannot
delete material it does not hold: use the provider's destroy verb (e.g.
`vault delete transit/keys/<name>`, `aws kms schedule-key-deletion`).

---

## External KMS providers (ADR-028)

### What ships

The `TenantKmsProvider` trait and five implementations exist in
`kiseki-keymanager`: `internal_provider.rs`, `vault_provider.rs`,
`aws_provider.rs`, `gcp_provider.rs`, `azure_provider.rs`. **None is
constructed by `kiseki-server`** — the trait is referenced only inside
the `kiseki-keymanager` crate and its tests — and there is no
configuration surface to select a provider per tenant. KMIP and PKCS#11
providers do not exist. Recorded in §2 of
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

Everything below is the ADR-028 design: **specified, not built** as an
operator-selectable feature.

### Provider comparison (specified)

| # | Backend | Transport | Material model | Key material location | Code |
|---|---------|-----------|----------------|----------------------|------|
| 1 | Kiseki Internal | In-process | Local | Separate Raft group in Kiseki | implementation exists, unwired |
| 2 | HashiCorp Vault | HTTPS | Local (cached) | Vault Transit engine | implementation exists, unwired |
| 3 | KMIP 2.1 | mTLS (TTLV) | Remote or local | KMIP server / HSM | does not exist |
| 4 | AWS KMS | HTTPS | Remote only | AWS KMS | implementation exists, unwired |
| 5 | PKCS#11 v3.0 | Local (FFI) | Remote only (HSM) | Hardware Security Module | does not exist |

GCP and Azure implementations also exist (unwired) but are not in the
ADR-028 table.

### Provider invariants (specified)

- I-K16: Provider abstraction is opaque to callers. No correctness
  decision depends on which backend is selected.
- I-K17: Wrap/unwrap operations include AAD (chunk_id) binding. A
  wrapped blob cannot be spliced from one envelope to another.
- I-K18: Provider is validated on configuration: connectivity test,
  wrap/unwrap round-trip, certificate chain. Validation failure prevents
  tenant activation.
- I-K19: Internal provider stores tenant KEKs in a separate Raft group
  from system master keys.
- I-K20: Provider migration (e.g., Internal to Vault) requires
  re-wrapping all existing envelopes. Migration is background, audited,
  and preserves data availability throughout.

### Provider 1: Kiseki Internal (default)

Zero-configuration default. Kiseki manages tenant KEKs internally in a
Raft group separate from system master keys. Suitable for
single-operator deployments.

**Security trade-off**: Internal mode does not provide the full
two-layer security guarantee. Compromise of both the system key store
and the tenant key store yields full access. Compliance-sensitive
tenants should use an external provider.

### Provider 2: HashiCorp Vault

Uses Vault's Transit secrets engine for encryption-as-a-service:

| Kiseki operation | Vault API |
|-----------------|-----------|
| `wrap` | `POST /transit/encrypt/:name` (with `context` = AAD) |
| `unwrap` | `POST /transit/decrypt/:name` (with `context` = AAD) |
| `rotate` | `POST /transit/keys/:name/rotate` |
| `rewrap` | `POST /transit/rewrap/:name` (server-side, no plaintext exposure) |
| `destroy` | `DELETE /transit/keys/:name` |

### Provider 3: KMIP 2.1 (not implemented)

Standards-based integration with enterprise KMS and HSM appliances,
using mTLS over the TTLV binary protocol. No code exists.

### Provider 4: AWS KMS

Cloud-native KMS integration. Key material never leaves AWS. All
wrap/unwrap operations are remote HTTPS calls. Suitable for hybrid
cloud deployments.

### Provider 5: PKCS#11 v3.0 (not implemented)

Direct HSM integration via the PKCS#11 C API (FFI), with key material
staying in the HSM. No code exists.

---

## OIDC integration

Tenant identity providers can be integrated for second-stage
authentication (I-Auth2). This is optional and orthogonal to the KMS
provider choice.

When configured, workload-level identity is validated against the
tenant admin's authorization via OIDC/JWT tokens, providing "authorized
by my tenant admin" on top of the mTLS-based "belongs to this cluster"
identity.

Keycloak is included in the development Docker Compose stack for OIDC
testing.

---

## Operational checklist

### Key rotation schedule

| Key type | Recommended interval | Enforcement |
|----------|---------------------|-------------|
| System master key | Quarterly | `kiseki-admin keys rotate`, by a cluster admin; then `keys retire` for the chunks of old data |
| Tenant KEK | Per tenant policy | At the tenant's own KMS; no Kiseki integration ships |
| TLS certificates | Annual | Cluster CA renewal. Revocation via `KISEKI_CRL_PATH` is checked by the storage node's and the keyserver's TLS listeners (#339) |

### Monitoring key health

```bash
# The system key epochs one node holds; the current one seals
kiseki-admin --endpoint http://node1:9090 keys status

# Per node: after a rotation each follows at its own next check
for n in node1 node2 node3; do
  kiseki-admin --endpoint http://$n:9090 --json keys status
done
```

There is no `kiseki-server keymanager …` subcommand and no tenant-KMS
connectivity check. `kiseki_key_rotation_total` and
`kiseki_crypto_shred_total` are registered but never incremented; do
not monitor them.

### Key material security

What ships:

- `SystemMasterKey` and `TenantKek` material is `mlock`ed and marked
  `MADV_DONTDUMP` when created (`kiseki-crypto/src/keys.rs`,
  `mem_protect.rs`; `MADV_DONTDUMP` is Linux-only).
- Keys are zeroized on drop.
- Disable core dumps yourself with `LimitCORE=0` in the systemd unit
  (the shipped unit in [Deployment](deployment.md) does).

Specified, not wired:

- Process-wide `disable_core_dumps` / `lock_memory_pages` and the
  runtime integrity monitor that detects ptrace, `/proc/pid/mem` access
  and debugger attachment (I-O7) exist in
  `kiseki-server/src/integrity.rs` but have no caller (#9 in
  [`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md)).
- seccomp filtering of key-handling threads: no code exists.
