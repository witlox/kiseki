# Encryption Model

Kiseki uses a two-layer encryption architecture (ADR-002, model C) that
separates data encryption from access control. One encryption pass
protects data; key wrapping controls who can read it.

The confidentiality property this serves is clause (N) of
[The Correctness Theorem](theorem.md): without a tenant's key, nothing
observable depends on that tenant's plaintext beyond the declared
declassification of D12 (lengths and, for default-dedup tenants, chunk
IDs). Several mechanisms on this page are specified but not enforced
on the shipped system. Each is marked below and tracked in
[`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

---

## Two-layer architecture

```
┌─────────────────────────────────────────────────┐
│              Tenant Layer (access)              │
│                                                 │
│  Tenant KEK (controlled by tenant admin)        │
│  wraps the system DEK for tenant-scoped access  │
│                                                 │
│  Destroying the tenant KEK = crypto-shred       │
│  (all tenant data rendered unreadable)           │
├─────────────────────────────────────────────────┤
│              System Layer (data)                │
│                                                 │
│  System DEK encrypts chunk data (AES-256-GCM)   │
│  System KEK wraps system DEKs                    │
│  Always on -- no unencrypted chunks              │
└─────────────────────────────────────────────────┘
```

**System layer**: The system DEK encrypts every chunk using AES-256-GCM.
System DEKs are derived per-chunk using HKDF-SHA256 from a master key
(ADR-003). The system KEK wraps system DEKs and is managed by the cluster
admin via the system key manager.

**Tenant layer**: The tenant KEK wraps the system DEK for tenant-scoped
access control. There is no double encryption -- one data encryption pass,
with key wrapping for access control. The tenant admin controls the tenant
KEK via the tenant KMS.

---

## Envelope structure

Each chunk is stored as an envelope containing:

```
┌──────────────────────────────────────────┐
│  Envelope                                │
│                                          │
│  ┌──────────────────────────────────┐    │
│  │  Ciphertext (AES-256-GCM)       │    │
│  │  (encrypted chunk data)          │    │
│  └──────────────────────────────────┘    │
│                                          │
│  auth_tag (16 bytes, GCM tag)            │
│  nonce (12 bytes, derived per chunk)     │
│  system_epoch                            │
│  tenant_epoch (optional)                 │
│  tenant_wrapped_material (optional)      │
│  chunk_id (content-addressed)            │
└──────────────────────────────────────────┘
```

These are the fields of the Rust `Envelope` struct
(`kiseki-crypto/src/envelope.rs`). Unauthenticated encryption is never
acceptable (I-K7). Assumption A-R2 asks for an algorithm identifier in
the envelope for crypto-agility: the wire form `kiseki.v1.Envelope`
carries one, but the struct persisted to disk does not — see
[Security Model](../security/model.md#known-gap-envelope-algorithm-identifier).

---

## Key derivation

System DEKs are derived locally on each storage node using HKDF-SHA256
(ADR-003). No DEK-per-chunk RPC is required:

```
system_dek = HKDF-SHA256(
    ikm  = master_key[epoch],
    salt = chunk_id,
    info = "kiseki-chunk-dek-v1"
)
```

DEK derivation is deterministic -- the same chunk ID and epoch always
produce the same DEK (ADR-044 also derives the nonce deterministically,
so identical plaintext yields an identical envelope for dedup).

**Shipped key manager.** ADR-007 specifies a Raft-replicated system key
manager. The server instead runs a per-node `PersistentKeyStore`, and
the runtime's own comment says the key manager "is bootstrapped with a
fixed key"; the rotation monitor is not wired
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) #5).

---

## Key rotation

Key rotation is epoch-based (I-K6):

1. The admin triggers rotation (system or tenant level)
2. A new epoch is created with fresh key material
3. New data is encrypted with the current epoch's keys
4. Old data retains its epoch until background re-encryption migrates it
5. Two epochs coexist during the rotation window
6. Full re-encryption available as an explicit admin action for
   key-compromise incidents

This is the specified protocol. On the shipped server the rotation
monitor and re-wrap worker exist in `kiseki-keymanager` but are not
wired: the runtime carries a `TODO: Wire rotation_monitor::run_rotation_monitor()`
noting that it "need[s] a real KeyManagerOps reference from the Raft key
store".

---

## Crypto-shred

> **Not enforced.** `shred_tenant` and `check_shred_allowed`
> (`kiseki-crypto/src/shred.rs`) have no production caller
> ([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) #6),
> and the gateway's decrypt cache is not wiped after a shred
> (ADR-057 R4, accepted, not built;
> [escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-comments-that-claim-wiring-that-does-not-exist.md)).
> What follows is the specified protocol. Theorem corollary C2 states
> what it must achieve.

Destroying the tenant KEK renders all tenant data unreadable (I-K5):

```
1. Set retention hold (if compliance requires)
2. Destroy tenant KEK at tenant KMS
3. All wrapped system DEKs for this tenant become unwrappable
4. Chunk ciphertext remains on disk (system-encrypted) until GC
5. Physical GC runs separately when refcount = 0 AND no retention hold
```

The ordering contract (I-C2b): set hold before crypto-shred to prevent
race with GC. **Not enforced:** namespace retention holds do not block
physical GC today
([escalation 2026-12-11](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md)
B2; ADR-051 accepted, not built).

Client-side detection (I-CC12, specified): a periodic key health check
(default 30s) detects `KEK_DESTROYED` and triggers an immediate cache
wipe, with maximum detection latency
`min(key_health_interval, max_disconnect_seconds)`. **Not wired:**
`check_key_health_and_wipe` (`kiseki-client/src/policy.rs`) is called
only by tests.

---

## Chunk ID derivation

| Mode | Default (BLAKE3) | `KISEKI_CHUNK_HASH=sha256` | Cross-tenant dedup |
|---|---|---|---|
| Default | `BLAKE3(plaintext)` | `SHA-256(plaintext)` | Yes |
| Opted-out | `blake3::keyed_hash(derive_key(tenant_key), plaintext)` | `HMAC-SHA256(plaintext, tenant_key)` | No (zero co-occurrence leak) |

BLAKE3 has been the default since ADR-044 rev 2
(`kiseki-crypto/src/chunk_id.rs`); SHA-256 is selectable for FIPS
deployments. When a tenant opts out of cross-tenant dedup (I-X2, I-K10),
chunk IDs are a keyed hash under a tenant-specific key, so chunk IDs do
not reveal whether two tenants store the same data. For default-dedup
tenants they do: equal plaintexts have equal chunk IDs, which is the
declared declassification of theorem D12.

---

## Tenant KMS providers (ADR-028)

ADR-028 specifies five pluggable backends behind the `TenantKmsProvider`
trait. What the code contains differs:

| Provider | Key location | In code |
|---|---|---|
| Kiseki-Internal | On-cluster | Implemented; constructed only in tests |
| HashiCorp Vault | External | Implemented; constructed only in tests |
| KMIP 2.1 | External | Not built |
| AWS KMS | External | Implemented; constructed only in tests |
| PKCS#11 | External (HSM) | Not built |
| GCP KMS, Azure Key Vault | External | Implemented (not in ADR-028); constructed only in tests |

No production code path constructs a tenant KMS provider; the server's
key material comes from its per-node `PersistentKeyStore`. Per ADR-028,
provider selection is per-tenant at onboarding. The trait fully
encapsulates protocol differences -- callers never branch on provider type
(I-K16). Wrap/unwrap operations include AAD (chunk_id) binding to prevent
envelope splicing (I-K17).

---

## FIPS compliance

FIPS mode is **opt-in and off by default**. `kiseki-crypto`'s `fips`
feature (`default = []`) enables `aws-lc-rs/fips`; nothing in the
workspace enables it, and CI only `cargo check`s it. A FIPS deployment
must also set `KISEKI_CHUNK_HASH=sha256`, because the default chunk hash,
BLAKE3, is not a FIPS-approved primitive. The `kiseki-crypto` crate
provides:

- AES-256-GCM authenticated encryption
- HKDF-SHA256 key derivation
- BLAKE3 (default) or SHA-256 chunk-ID hashing
- keyed BLAKE3 or HMAC-SHA256 for opted-out chunk ID derivation
- `zeroize` integration for key material in memory

---

## Delta encryption

Log delta payloads (filenames, attributes, inline data) are encrypted
with the system DEK, wrapped with the tenant KEK (I-K3). The delta
envelope has structurally separated:

- **System-visible header** (cleartext or system-encrypted): sequence
  number, shard ID, hashed_key, operation type, timestamp
- **Tenant-encrypted payload**: the actual mutation data

Compaction operates on headers only and never decrypts tenant-encrypted
payloads (I-O2).

---

## Formal verification

Key rotation epoch windows (`I-K6`), strictly monotonic epoch progression,
atomic DEK re-wrap completion (`I-K20`), compliance-gated crypto-shredding
(`I-K5`, `I-C2b`), `DedupPolicy` ceiling admission (`I-K10`, `I-X2`,
[ADR-044](../decisions/adr/044-convergent-encryption-for-dedup.md)), and
KMS circuit-breaker transitions are proven as kernel functions in
`crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs` via
`inplace_key_epoch_dedup_kernel` — see
[Formal Verification (Lean 4)](formal-verification.md). A proof of a
kernel function is not enforcement: the `DedupPolicy` gate is called by
`derive_chunk_id`, but crypto-shred has no production caller and the
retention-hold GC veto is not enforced (see above).
