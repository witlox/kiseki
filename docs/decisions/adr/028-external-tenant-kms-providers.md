# ADR-028: External Tenant KMS Providers

**Status**: Accepted. What is built, and how it differs: "As built: a key of the tenant's own" (2027-01-01)
**Date**: 2026-04-22
**Context**: I-K11, ADR-002, ADR-003, ADR-007
**Adversarial review**: 2026-04-22 (8 findings: 2H 5M 1L, all resolved)

## Problem

ADR-002 defines a two-layer encryption model where tenant KEKs wrap
access to system DEK derivation material. The current implementation
hardcodes tenant KEK as a locally-managed `[u8; 32]` — there is no
mechanism for tenants to bring their own key management infrastructure.

HPC and enterprise tenants require integration with their existing KMS:
- Regulatory compliance (FIPS 140-2/3, Common Criteria, SOC 2)
- Centralized key lifecycle management
- Hardware-backed key storage (HSMs)
- Audit trails in their own systems
- Key escrow and disaster recovery under their own policies

## Decision

Introduce a **`TenantKmsProvider` trait** with five backend
implementations. Tenant KEK sourcing becomes pluggable per-tenant
via control-plane configuration. The system key manager (ADR-007)
remains unchanged — only the tenant KEK layer is externalized.

### Provider Backends

| # | Backend | Type | Standard | Transport | Material model |
|---|---------|------|----------|-----------|----------------|
| 1 | **Kiseki Internal** | Built-in | — | In-process | Local |
| 2 | **HashiCorp Vault** | Open source | Proprietary (Transit) | HTTPS | Local (cached) |
| 3 | **KMIP 2.1** | Standard | OASIS KMIP SP 800-57 | mTLS (TTLV) | Remote or local |
| 4 | **AWS KMS** | Cloud | AWS Sig V4 | HTTPS | Remote only |
| 5 | **PKCS#11 v3.0** | HSM | OASIS PKCS#11 | Local (FFI) | Remote only (HSM) |

**Material model**: "Local" = KEK material cached in Kiseki process
memory. "Remote" = material never leaves the provider; all
wrap/unwrap operations are remote calls. The trait fully encapsulates
this distinction — callers never branch on provider type.

### Provider 1: Kiseki Internal (default)

The existing behavior. Kiseki manages tenant KEKs internally.
Suitable for deployments where tenants trust the operator or where
external KMS is unavailable.

- Tenant KEK generated internally on tenant creation
- Stored in a **separate Raft group** from system master keys
  (independent compromise domain — see Security Considerations §6)
- Rotation managed by Kiseki's epoch mechanism
- No external dependency

This is the **zero-configuration default**. Existing tenants and
single-operator deployments use this without change.

**Security trade-off**: Internal mode does not provide the full
two-layer security guarantee of ADR-002. A compromise of both the
system key manager and the tenant key store (even though they are
separate Raft groups) yields full access. Compliance-sensitive tenants
should use an external provider where the tenant KEK is under the
tenant's own operational control.

### Provider 2: HashiCorp Vault (Transit secrets engine)

Vault's Transit engine provides encryption-as-a-service with key
versioning that maps cleanly to Kiseki's epoch model.

**Operations mapping**:

| Kiseki operation | Vault API |
|-----------------|-----------|
| `wrap` | `POST /transit/encrypt/:name` (with `context` = AAD) |
| `unwrap` | `POST /transit/decrypt/:name` (with `context` = AAD) |
| `rotate` | `POST /transit/keys/:name/rotate` |
| `rewrap` | `POST /transit/rewrap/:name` (server-side, no plaintext exposure) |
| `destroy` | `DELETE /transit/keys/:name` (after enabling deletion) |

**Authentication methods** (tenant-configurable):
- **TLS certificate** — maps to Kiseki's SPIFFE/mTLS identity
- **AppRole** — role_id + secret_id for service authentication
- **Kubernetes** — ServiceAccount JWT (for k8s-deployed Kiseki)
- **OIDC/JWT** — external IdP token

**Vault namespaces**: Multi-tenant Vault deployments use namespaces to
isolate tenant key material. The tenant's Vault namespace is configured
at onboarding.

**Caching**: Vault provider may optionally cache KEK material locally
(fetched via `POST /transit/datakey/plaintext/:name`). When caching is
disabled, all wrap/unwrap calls go through Vault directly. Caching mode
is configurable per tenant.

**Rust crate**: `vaultrs` (maintained, async, supports Transit engine).

### Provider 3: KMIP 2.1 (OASIS standard)

KMIP is the interoperability standard for enterprise key management.
A single KMIP client covers: Thales CipherTrust Manager, IBM Security
Guardium Key Lifecycle Manager, Fortanix SDKMS, Entrust KeyControl,
NetApp StorageGRID KMS, Dell PowerProtect, and any KMIP-compliant HSM.

**Relevant OASIS specifications**:
- KMIP Specification v2.1 (2019) — protocol and operations
- KMIP Profiles v2.1 — conformance levels
- KMIP Usage Guide v2.1 — implementation guidance

**Operations mapping**:

| Kiseki operation | KMIP operation |
|-----------------|---------------|
| `wrap` | `Encrypt` with Correlation Value (AAD) |
| `unwrap` | `Decrypt` with Correlation Value (AAD) |
| `rotate` | `ReKey` or `Create` + `Activate` + `Revoke` old |
| `destroy` (crypto-shred) | `Destroy` (state → Destroyed, irrecoverable) |

**Transport**: TTLV (Tag-Type-Length-Value) binary encoding over
mTLS. The KMIP spec mandates mutual TLS with X.509 certificates.

**Key object attributes**: KMIP keys carry rich metadata —
`Cryptographic Algorithm`, `Cryptographic Length`, `State`
(Pre-Active/Active/Deactivated/Compromised/Destroyed),
`Activation Date`, `Deactivation Date`. These map to Kiseki's
`EpochInfo` (is_current, migration_complete).

**Material model**: Depends on KMIP server configuration. Some servers
allow `Get` to extract key material (local caching). Others enforce
non-extractable keys (remote-only wrap/unwrap). The provider detects
this via `CKA_EXTRACTABLE` equivalent attribute and adapts.

**Rust implementation**: No mature KMIP crate exists. Implement a
minimal KMIP client covering the Symmetric Key Foundry Client profile
(KMIP Profiles v2.1 §4.1). The wire format (TTLV) is straightforward
— ~1500 lines for the operations Kiseki needs.

### Provider 4: AWS KMS (cloud KMS exemplar)

AWS KMS as the reference cloud implementation. Azure Key Vault and
GCP Cloud KMS follow the same adapter pattern.

**Operations mapping**:

| Kiseki operation | AWS KMS API |
|-----------------|-------------|
| `wrap` | `Encrypt` (with `EncryptionContext` = AAD) |
| `unwrap` | `Decrypt` (with `EncryptionContext` = AAD) |
| `rotate` | `CreateKey` + `CreateAlias` (manual) or `EnableKeyRotation` (automatic annual) |
| `rewrap` | `ReEncrypt` (server-side, no plaintext exposure) |

**Key difference**: With cloud KMS, the KEK material **never leaves
the cloud provider**. Kiseki sends the object secret (ADR-003 Rev 2) to KMS for wrapping/unwrapping. This is strictly more secure
than local caching but adds network latency per operation.

**Caching strategy**: Kiseki caches the **unwrapped derivation
parameters** (not the KEK itself, which never leaves KMS). The
existing `KeyCache` TTL mechanism applies — after TTL expiry, a
new `Decrypt` call to KMS is required.

**Auth**: IAM role assumption via STS, instance metadata, or
environment credentials. For Azure: AAD/Managed Identity. For GCP:
service account key or Workload Identity.

**Rust crates**: `aws-sdk-kms`, `azure_security_keyvault`,
`google-cloud-kms` (all maintained, async).

### Provider 5: PKCS#11 v3.0 (HSM direct)

For tenants with on-premises HSMs (Thales Luna, Utimaco, nCipher,
YubiHSM). PKCS#11 is the standard C API for cryptographic tokens.

**Relevant standards**:
- OASIS PKCS#11 v3.0 (2020) — Cryptographic Token Interface
- PKCS#11 Profiles v3.0 — baseline/extended profiles

**Operations mapping**:

| Kiseki operation | PKCS#11 function |
|-----------------|-----------------|
| `wrap` | `C_WrapKey` (AES-KWP per RFC 5649, with `pParameter` = AAD) |
| `unwrap` | `C_UnwrapKey` |
| `rotate` | `C_GenerateKey` + `C_DestroyObject` (old, after migration) |
| `destroy` | `C_DestroyObject` |

**Material model**: Remote only. HSM keys are `CKA_SENSITIVE` and
`CKA_EXTRACTABLE=FALSE` by default — material never leaves the HSM.
All wrap/unwrap operations execute on the HSM hardware. Kiseki caches
unwrapped object secrets (same as cloud KMS model).

**Transport**: Local — PKCS#11 is a C shared library (`.so`/`.dylib`)
loaded via FFI. The HSM may be network-attached (e.g., Luna Network
HSM), but the PKCS#11 interface is local to the host.

**Rust crate**: `cryptoki` (maintained, wraps PKCS#11 C API).

## Trait Interface

```rust
/// Provider for tenant key encryption keys (KEKs).
///
/// Each tenant configures exactly one provider. The provider handles
/// authentication, key lifecycle, and wrapping/unwrapping operations.
/// The trait fully encapsulates the provider's material model — callers
/// never need to know whether wrapping happens locally or remotely.
///
/// Providers that cache KEK material locally (Internal, Vault) manage
/// their own cache internally. Providers where material never leaves
/// the backend (AWS KMS, PKCS#11) perform remote wrap/unwrap calls.
/// The caller's code path is identical in both cases.
#[async_trait]
pub trait TenantKmsProvider: Send + Sync {
    /// Wrap a secret input to DEK derivation with the tenant KEK: an
    /// object secret, or the tenant root (ADR-003 Rev 2, ADR-044 rev 3).
    /// The `aad` binds the wrapped ciphertext to its object (the
    /// object_id), preventing splice attacks. Returns an opaque blob,
    /// stored with the delta or the chunk reference.
    async fn wrap(
        &self,
        tenant: &OrgId,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, KmsProviderError>;

    /// Unwrap a secret wrapped by `wrap`.
    /// The `aad` must match the value used during wrapping.
    async fn unwrap(
        &self,
        tenant: &OrgId,
        ciphertext: &[u8],
        aad: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, KmsProviderError>;

    /// Rotate the tenant KEK to a new version/epoch.
    /// Returns the new provider-specific epoch identifier.
    async fn rotate(
        &self,
        tenant: &OrgId,
    ) -> Result<KmsEpochId, KmsProviderError>;

    /// Re-wrap ciphertext from old key version to current version
    /// without exposing plaintext (server-side re-wrap where supported).
    /// Falls back to unwrap + wrap if the provider doesn't support
    /// server-side re-wrap. The `aad` is preserved across the re-wrap.
    async fn rewrap(
        &self,
        tenant: &OrgId,
        old_ciphertext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, KmsProviderError>;

    /// Destroy the tenant KEK (crypto-shred). Irrecoverable.
    /// Also purges any locally cached material for this tenant.
    async fn destroy(
        &self,
        tenant: &OrgId,
    ) -> Result<(), KmsProviderError>;

    /// Check provider health and connectivity.
    async fn health(&self) -> KmsHealthStatus;

    /// Provider name for logging and diagnostics (never includes
    /// credentials or key material).
    fn provider_name(&self) -> &'static str;
}
```

**AAD usage**: Callers pass `chunk_id.as_bytes()` as `aad` for
per-chunk envelope wrapping. Each provider maps `aad` to its native
authenticated context mechanism:

| Provider | AAD mechanism |
|----------|-------------|
| Internal | AES-256-GCM additional data (existing `"kiseki-tenant-wrap-v1"` prefix + aad) |
| Vault | Transit `context` parameter (base64-encoded) |
| KMIP | `Correlation Value` attribute on Encrypt/Decrypt |
| AWS KMS | `EncryptionContext` key-value map (`{"chunk_id": "<hex>"}`) |
| PKCS#11 | `pParameter` field in mechanism struct |

## Tenant Configuration

Stored in the control plane (`kiseki-control`) per-tenant:

```rust
pub struct TenantKmsConfig {
    /// Provider type.
    pub provider: KmsProviderType,
    /// Provider-specific endpoint (URL, socket path, or "internal").
    pub endpoint: String,
    /// Authentication configuration. All secret fields use Zeroizing
    /// wrappers and implement Debug redaction (I-K8 extended).
    pub auth: KmsAuthConfig,
    /// Key identifier within the provider.
    pub key_name: String,
    /// Provider namespace (Vault namespace, KMIP group, KMS alias prefix).
    pub namespace: Option<String>,
    /// Cache TTL override (bounded by I-K15: 5s-300s).
    pub cache_ttl_secs: Option<u64>,
}

pub enum KmsProviderType {
    Internal,
    Vault,
    Kmip,
    AwsKms,
    AzureKeyVault,
    GcpCloudKms,
    Pkcs11,
}

/// Authentication configuration for external KMS providers.
///
/// All secret fields use `Zeroizing<String>` for automatic memory
/// clearing on drop. The `Debug` impl prints variant names only —
/// never credential contents (I-K8 extended to provider credentials).
pub enum KmsAuthConfig {
    /// Internal provider — no external auth needed.
    None,
    /// mTLS client certificate (KMIP, Vault TLS auth).
    TlsCert {
        cert_pem: String,
        key_pem: Zeroizing<String>,
    },
    /// Vault AppRole.
    AppRole {
        role_id: String,
        secret_id: Zeroizing<String>,
    },
    /// OIDC/JWT token (Vault, cloud providers).
    Oidc {
        token_endpoint: String,
        client_id: String,
    },
    /// AWS IAM role assumption.
    AwsIamRole {
        role_arn: String,
        region: String,
    },
    /// Azure Managed Identity or Service Principal.
    AzureIdentity {
        tenant_id: String,
        client_id: String,
    },
    /// GCP Service Account.
    GcpServiceAccount {
        credentials_json: Zeroizing<String>,
    },
    /// PKCS#11 library path + slot/pin.
    Pkcs11 {
        library_path: String,
        slot_id: u64,
        pin: Zeroizing<String>,
    },
}
```

**I-K8 extended**: `KmsAuthConfig` implements `Debug` with redaction:
```rust
impl fmt::Debug for KmsAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "KmsAuthConfig::None"),
            Self::TlsCert { .. } => write!(f, "KmsAuthConfig::TlsCert(***)"),
            Self::AppRole { role_id, .. } => write!(f, "KmsAuthConfig::AppRole({})", role_id),
            // ... all variants redact secret fields
        }
    }
}
```

## Caching and Fallback

The existing `KeyCache` (cache.rs) is reused for providers with local
material. Remote-only providers (AWS KMS, PKCS#11) cache unwrapped
object secrets and the tenant root instead.

| Provider | What is cached | Cache miss action |
|----------|---------------|-------------------|
| Internal | KEK material (32 bytes) | Fetch from tenant key Raft store |
| Vault | KEK material or nothing (configurable) | `POST /transit/decrypt` |
| KMIP | KEK material or nothing (depends on server) | `Encrypt`/`Decrypt` operation |
| AWS KMS | Unwrapped object secrets, tenant root | `Decrypt` API call |
| PKCS#11 | Unwrapped object secrets, tenant root | `C_UnwrapKey` |

**I-K15 applies**: Cache TTL bounded to [5s, 300s] regardless of
provider. This ensures crypto-shred takes effect within the TTL
window even if the external KMS is ahead of Kiseki's cache.

**Provider unavailability**:
- Within TTL window: cached material serves reads (degraded mode)
- Beyond TTL: reads fail with `TenantKekUnavailable` (retriable)
- Writes always require fresh validation (no stale-cache writes)

**Resilience** (adversarial finding #5):
- **Circuit breaker** per provider endpoint: open after 5 consecutive
  failures/timeouts, half-open probe every 30s
- **Jittered cache TTL**: actual TTL = configured TTL ± 10% (random)
  to prevent synchronized expiry across storage nodes
- **Concurrency limit**: max 10 concurrent KMS requests per tenant
  per storage node (backpressure, not queuing)
- **Timeout bounds**: 2s connect timeout, 5s operation timeout for
  all network-based providers

**I-K11 unchanged**: Kiseki provides no escrow. If the tenant loses
access to their external KMS and has no backup, their data is
unrecoverable. This is documented and accepted.

## Provider Migration

Changing a tenant's KMS provider (e.g., Internal → Vault) requires
re-wrapping all existing envelopes (adversarial finding #3):

1. Provision new KEK in the target provider
2. Configure the new provider as "pending" in control plane
3. Background re-wrap: for each envelope, `old_provider.unwrap()` →
   `new_provider.wrap()` with the same AAD
4. Track progress (same mechanism as epoch re-wrap: `RewrapProgress`)
5. Once 100% re-wrapped, atomically switch active provider
6. Decommission old provider KEK

During migration, reads use whichever provider matches the envelope's
`tenant_epoch`. The envelope carries a provider-version tag to
disambiguate.

**Constraint**: Provider migration is an operator-initiated,
audited action. It cannot be triggered by the tenant API alone.

## Crypto-Shred Interaction

Crypto-shred (tenant KEK destruction) behavior per provider:

| Provider | Crypto-shred mechanism |
|----------|----------------------|
| Internal | Delete KEK from tenant key store; purge cache |
| Vault | `POST /transit/keys/:name/config` with `deletion_allowed=true`, then `DELETE /transit/keys/:name` |
| KMIP | `Destroy` operation (state → Destroyed, irrecoverable) |
| AWS KMS | `DisableKey` (immediate, blocks all operations) + `ScheduleKeyDeletion` (permanent, 7-30 day window) |
| PKCS#11 | `C_DestroyObject` |

**AWS KMS**: `DisableKey` is called immediately on crypto-shred to
block all wrap/unwrap operations. `ScheduleKeyDeletion` follows for
permanent destruction. The 7-day AWS-enforced waiting period applies
to permanent deletion only — the key is operationally dead from the
moment `DisableKey` is called. The `health()` check reports
`supports_immediate_shred: true` (via DisableKey) so tenants can
verify crypto-shred SLA compliance at configuration time.

## Security Considerations

1. **Credential protection**: KMS auth credentials stored in the
   control plane are encrypted at rest with the system master key.
   All secret fields use `Zeroizing<String>` for memory protection.
   `Debug` implementations redact all credential content (I-K8
   extended). Credentials are excluded from core dumps via
   `MADV_DONTDUMP` on the containing allocation.

2. **Network isolation**: External KMS calls are made from storage
   nodes, not the control plane. This avoids routing tenant data
   through the control plane. mTLS is required for all network-based
   providers.

3. **Provider compromise**: If a tenant's external KMS is compromised,
   only that tenant's data is at risk. System master keys and other
   tenants are unaffected (tenant isolation, I-T3).

4. **Mixed providers**: Different tenants can use different providers.
   A single Kiseki cluster can serve tenants using Vault, AWS KMS,
   and internal management simultaneously.

5. **FIPS compliance**: The HKDF derivation and AES-256-GCM encryption
   remain on Kiseki's FIPS-validated aws-lc-rs module regardless of
   provider. The external KMS only handles the tenant KEK wrapping
   layer — the system encryption layer is always FIPS.
   - **Corrected 2027-01-02:** the module is the FIPS one only in a build
     with the feature `fips`, and no release is one. In that build too the
     encryption of stored data is no service that FIPS approves: the nonce
     is derived (ADR-003), and the module's policy asks for AES-GCM that the
     module draws the nonce itself. See `docs/secure/model.md`, "FIPS".

6. **Internal provider isolation**: Tenant KEKs in Internal mode are
   stored in a **separate Raft group** from system master keys.
   - **Amended 2026-12-16 (owner decision, #332):** both groups run
     inside `kiseki-keyserver` (ADR-007). Each has its own log, its own
     at-rest sealing key (a distinct derivation label) and its own data
     directory, so a stolen copy of one group's storage does not yield
     the other's keys.
   - **What this does not give:** a compromise of the keyserver process,
     or of an operator with access to it, yields both system master keys
     and Internal-mode tenant KEKs. The earlier text called the two
     groups "an independent compromise domain"; in one process they are
     not.
   - Compliance-sensitive tenants should use an external provider where
     the KEK is under their own operational control; that is the
     independent domain (#345, #346).

## Implementation Phases

1. **Phase K1**: `TenantKmsProvider` trait + Internal backend (refactor
   current code to use the trait; no behavioral change)
2. **Phase K2**: Vault backend (Transit engine, `vaultrs` crate)
3. **Phase K3**: KMIP 2.1 backend (custom TTLV client, ~1500 lines)
4. **Phase K4**: AWS KMS backend (`aws-sdk-kms` crate)
5. **Phase K5**: PKCS#11 backend (`cryptoki` crate)

Phases K2-K5 are independent and can be built in any order.

## Alternatives Considered

1. **BYOK (Bring Your Own Key) upload model**: Tenant uploads raw key
   material to Kiseki. Rejected — defeats the purpose of external KMS
   (key material leaves tenant's control boundary).

2. **Single cloud KMS only**: Support only AWS KMS. Rejected — HPC
   customers are frequently on-premises or multi-cloud.

3. **KMIP only**: Use KMIP as the sole external standard. Rejected —
   Vault and cloud KMS are too prevalent to ignore, and KMIP client
   implementation cost is non-trivial.

4. **No internal provider**: Require all tenants to configure external
   KMS. Rejected — creates unnecessary deployment friction for simple
   or single-operator clusters.

5. **`fetch_kek` in trait interface**: Original design included
   `fetch_kek() -> Option<TenantKekMaterial>` with `None` for cloud
   providers. Rejected after adversarial review — leaky abstraction
   that forces callers to branch on provider model. `wrap`/`unwrap`
   as the universal interface fully encapsulates the distinction.

## Adversarial Review Findings (2026-04-22)

| # | Severity | Finding | Resolution |
|---|----------|---------|------------|
| 1 | High | Credential fields as plaintext `String` | `Zeroizing<String>` + Debug redaction |
| 2 | High | `fetch_kek` leaky abstraction | Removed; `wrap`/`unwrap` are universal |
| 3 | Medium | No provider migration path | Migration protocol documented |
| 4 | Medium | No AAD in wrap/unwrap | `aad: &[u8]` parameter added |
| 5 | Medium | No rate limiting/circuit breaker | Circuit breaker + jitter + limits specified |
| 6 | Medium | PKCS#11 `C_GetAttributeValue` violates HSM model | Removed; HSM uses `C_WrapKey`/`C_UnwrapKey` only |
| 7 | Medium | Internal KEK co-located with system keys | Separate Raft group for tenant KEKs |
| 8 | Low | AWS KMS 7-day deletion window | `DisableKey` immediate + `ScheduleKeyDeletion` deferred |

## As built: a key of the tenant's own (rev 4, 2027-01-01)

Until now no part of this ADR had a way into the running system (#345, #346):
there was a trait, four clients that nothing called, and no configuration. This
section says what is built and where it departs from the text above. Where the
two differ, this section holds. Built is one provider, the Transit engine of
HashiCorp Vault (OpenBao has the same interface).

The owner said on 2026-12-18 that the system is self-contained and has no
external crypto-shred, and on 2026-12-29 that the features behind the proven
functions are built, this one among them. Both hold: no cluster and no tenant
needs a provider, and what Kiseki itself promises about a shred (`I-K5`,
`I-K22`) does not rest on one.

**P1. Two halves.** Nothing changes in what the tenant key group does: it makes
a KEK per epoch and a root for each tenant, and rotates and shreds them. For a
tenant with a key of its own these are only one half. The other half is a
*share*: 32 random bytes, one per tenant, that the group stores only as the
tenant's provider has wrapped them. A node gets both, has the provider unwrap
the share, and derives the KEKs and the root that it works with from the two
halves:

```
kek[e] = HKDF-SHA256(ikm = group_kek[e] || share, info = "kiseki-own-key-kek-v1"   || tenant || e)
root   = HKDF-SHA256(ikm = group_root   || share, info = "kiseki-own-key-root-v1"  || tenant)
check  = HKDF-SHA256(ikm = share,                 info = "kiseki-own-key-check-v1" || tenant)
```

The root has no epoch in it, so a rotation of the group's half leaves names,
dedup and credentials as they are. `check` is stored next to the wrapped share.
A node compares it each time that it opens one, before it derives anything: with
a wrong share everything would seem to work, and no other node could read what
this one wrote. What is not 32 bytes long, or does not match, is a failure of
the provider. The share is wiped once the keys are derived.
- *The keyserver* (its memory, disks, backups, and who operates it) has one
  half and the wrapped other one. It can open nothing of that tenant. Nor can it
  name a share that it knows, or say that the tenant has Internal keys: a node
  takes only a share that the tenant's admin has recorded in the control plane
  (P3). That begins with the record. What a dishonest keyserver hands out between
  the mark and the record a node takes for Internal keys, so nothing should be
  stored for the tenant before the command of P3 has ended well.
- *The provider* and who operates it learn the share. Without the half in the
  key group that opens nothing either, so the tenant's key admin cannot make
  the credentials of the tenant's identities (ADR-058, ADR-059).
- *A storage node* has the derived keys in memory for as long as `I-K15` lets
  it, as with Internal keys (`I-O3`, D26c). Who takes them out of there can open
  what it gets of that tenant's data, also after the provider's key is gone.
- *A share is for the tenant's life.* Who learned it, from a node or as the
  provider's operator, keeps it; to change the key at the provider does not
  change that. From then on the group's half is all that protects the data, and
  every old disk of a keyserver has that half.
- *Who holds the cluster's certificate authority* can make itself a node, and
  is not shut out. The tenant sees each use in its provider's audit log, and
  there only.
- Wrapping each object's secret at the provider, as the table above has it for
  remote-only providers, is a request per object and is not built.
- All that a node does with the derived keys is the same code as for Internal
  keys (`I-K16`).

**P2. Said before the first key.** A tenant without keys gets them with the
first request that needs any, also one of a mount or of somebody else's. So
that this does not decide the matter, the tenant key group has a mark for a
tenant: *takes a key of its own*. A cluster admin sets it when the tenant is
made, before anybody has a certificate of it, or the tenant's admin later. While it is set and no provider is in force,
the group makes no keys for that tenant, and everything that needs them is
refused. It is refused for a tenant that has keys: what is stored under them
would have to be wrapped again (`I-K20`), which is not built. Only the
tenant's admin can take it back (`I-T4`), until a node has wrapped a share for
the tenant: from then on the nodes may have it on record (P3) and would refuse
Internal keys. A cluster admin who could would decide against the tenant for good. The
refusal to make keys is one that can be tried again, and never the answer that stands for a
shredded tenant, upon which mounts wipe what they have. The cluster's own tenant and the bootstrap
tenant cannot have it.

**P3. Only the tenant's admin says which key.** Four steps, which one command
does:
1. *Ask.* The admin gives the configuration to the keyserver, with the
   certificate that a shred needs (D26a-ii). It is stored as the tenant's
   *proposal* with a random id, and is not in force. With it goes the hash of a
   secret that the admin's tool has drawn.
2. *Fill.* The admin gives a storage node the id, the secret and a digest of the
   configuration. The node takes the proposal from the key group and refuses it
   if it is not the one of the digest: otherwise who runs a keyserver could put
   a key of its own there, and would have the share. It checks the provider (P5),
   and adds the wrapped share and its check value. The group takes that only
   with the secret, so from the node that the admin chose, and only once.
   Then the admin gives id and digest to another node, which opens the share and
   compares the check value. The tool sees to it that it is another one, by the
   name in its certificate and not by what it says of itself, and that both have
   opened the same share. A cluster of several nodes cannot do without.
3. *Record.* The admin gives the check value to the node that leads the control
   plane. It looks whether the proposal has that very share, and records it for
   the tenant. From then on no node takes anything else of a keyserver for that
   tenant: no keys without a share, and no share that is not recorded. What was
   recorded stays, 64 per tenant at most, so that no order of steps can lock a
   tenant out of its data. A tenant that has recorded 64 and has none in force yet
   gets no further, and nothing of it is lost. Only this node takes the request, and no node passes it
   on: a node that was taken over could otherwise record a share for any tenant
   with Internal keys, whose data nobody could open then. One that leads the
   control plane, or gets itself elected, can: who leads that group can write
   anything into it, and nothing takes a record back.
   Then the tool waits until no node can still work with keys that it got before:
   a minute, for the age of a node's copy, and the TTL of `I-K15`, 125 s by default.
   Otherwise a dishonest keyserver could hand out keys of its own just before the
   record, and the first data of the tenant would be under them. The node that
   records says how long it takes, by when the share was first recorded, so it is
   nothing for a change of the configuration. The TTL has to be the same on all
   nodes.
4. *Adopt.* The admin adopts the proposal by id and digest at the keyserver.
   This is one entry in the group's log, and the only one that puts anything in
   force. It is refused, when it is applied, if the proposal is not filled, has
   ended, is another one by now, or the tenant was shredded.

So a node that was taken over can neither choose a key nor put one into force
(D26a keeps destroying from nodes). The worst it does is to fill a proposal
with rubbish, which the second node sees.
- A proposal ends after an hour, with the next one, with a shred, and when the
  mark is taken back. To adopt the id that is in force already is answered with
  yes, so that a lost answer can be asked for again.
- A node that may ask providers judges by its copy of the control plane, if that is
  at most a minute old, as it judges rights (ADR-059 D7). With an older one it
  takes no tenant's keys, Internal ones neither: the wait above counts on it. So
  when the control plane is away for longer, such a node is without keys once
  those that it has are over. It refuses clients' requests by then anyway. If a
  share is not in the copy, the node asks for the newest state before it refuses.
- A start waits for a recent copy, within the 30 s of P8. A node that is not in the
  control plane yet waits for all of them.
- A node without `KISEKI_KMS_HOSTS` uses its copy as it is, so that clusters
  without providers stay as they were. All nodes have to have the setting for that
  reason too.
- Not covered: a node with a longer TTL than the one that records, and a machine
  that was paused as a whole and has missed the wait.
- A server of one node has no control plane. There the keyserver is believed.
- All of it is recorded for audit before it happens (`I-A7`): the mark, asking,
  filling, the record and adopting, with the tenant, the id and the node, without the
  address.
- The texts are limited: 64 KiB for the authority, 256 bytes for each other one,
  and a tenant may be marked or ask 24 times a day, both together, since the
  group's log only grows. A step that is refused or changes nothing is no entry.

**P4. To change it** is the same: a new address or authority, a new version of
the key, another key, another provider. The node that fills opens the share with
the configuration in force, or with an earlier one, and wraps it for the new one.
It takes only one whose share is recorded (P3): who runs a keyserver could
otherwise say that a share of its own is in force, and would have it wrapped for
the tenant. The share stays, so its check value has to be the same, or the group
refuses the proposal. Nothing that is stored has to be wrapped again.
- The group keeps every configuration that was in force, with its wrapped share,
  until the admin drops it by its id. If a new one turns out bad, the admin
  proposes an earlier one again. At most eight are kept.
- While the group has made no keys for the tenant, a proposal may have a new
  share. So a first configuration that turns out bad is no dead end.
- After a change the old key still opens the old wrapped share, which stays on
  the keyservers' disks until the tenant is shredded (ADR-003, "Destroying the key"). The command says so, and that to destroy the old
  key ends the way back; that should wait until every node has opened the new
  one.

**P5. What is checked** (`I-K18`), by the node that fills:
- the address is `https://host[:port]` and nothing more, and the operator of
  the cluster permits the host (`KISEKI_KMS_HOSTS`, as for identity providers
  in ADR-059 D2), a port other than 443 only if it is named there. Without that list there is no provider. A redirect is not
  followed, and is an error of its own, since a standby node may send one;
- mount, role, key and namespace are made of letters, digits, `_`, `-` and
  inner dots, a namespace also of `/` between such parts. They go into a path
  and a header;
- the provider's certificate is good under the authority that the tenant gives,
  and only that one; the public ones count if it gives none;
- the node can log in, wrap the share, and open it again;
- with other associated data the provider answers 400, and after that the right
  ones still open it. Any other answer fails the check. Not every type of key
  takes associated data, and without it `I-K17` would not hold;
- an answer is read up to 64 KiB, and a login with what follows it has 5 s in
  all, 2 s of them for the connection.

What the admin is told does not say whether a role or a key is missing or
belongs to somebody else.

**P6. No stored secret.** A node logs in with its own fabric certificate
(Vault's `cert` method, TLS 1.3). There is no credential of the tenant to keep.
The token that it gets is kept in locked memory for half its life. A 403 leads
to one new login. The other ways to log in listed above are not built.
- The tenant's provider has to let in nodes only, by the name in the
  certificate (`spiffe://cluster/fabric/*`). The same authority signs the
  certificates of keyservers, admins and other tenants' clients: with a role
  that takes all of them, a stolen keyserver disk has both halves and the way
  to open them. The guide says so first, and how the provider gets the
  cluster's revocation list, without which an evicted node is still let in.
- A tenant could name another tenant's key. It gains nothing of the other's,
  since the associated data has the tenant's id in it, and depends on the other
  from then on. The other one learns a share, which is worth nothing by itself.
  Kiseki does not refuse it: that would tell one tenant what another has set.
- A token stays good when its role is withdrawn or its node is evicted. The node
  asks with it for up to half its life, 10 minutes at most, and the connection is
  given up with it. The tenant ends that at once by taking the tokens back at its
  provider. The guide says how.
- The right that a node needs is `update` on `encrypt` and `decrypt` of that
  one key. With `create`, a mistyped name makes a new key.

**P7. Associated data** is a fixed label and the tenant's id, as
`associated_data`. The text above names `context`; that is the input of a
derivation, and authenticates nothing when the key is not a derived one.

**P8. Asking, and no answer.** The key group is asked at every fetch, so a shred
in Kiseki is heard whatever the provider does. Then the provider is asked, one
question at a time per tenant and node.
- Who comes meanwhile waits and shares the answer. 256 may wait per tenant; the
  rest is told to try again. A share serves for 2 s, a failure for 1 s; what the
  key group says is never kept beside the derived keys. An answer carries the
  time at which the older of its two questions *began*, and the TTL of `I-K15`
  and the age that a mount is told (`I-CC12`) count from there.
- When a mount asks whether the keys are still there, the answer also renews the
  keys that the node holds. A failure drops them only if the tenant was shredded
  or their TTL is over.
- For such a tenant the TTL is 15 s at least, or a slow answer could be over
  when it comes.
- After 5 failures in a row the node does not ask for 30 s, then once, and so on
  until an answer is good (`circuit_breaker_allows_request`). Meanwhile what
  needs the keys fails at once and can be tried again. This is about the
  provider alone, not the key group, and by a clock that only goes forward.
- The breaker is per tenant and configuration, not per address as above: no
  tenant is cut off by what another has configured, and a new configuration
  begins anew. Filling and checking a proposal neither count nor are held back.
- Every failure counts, a refusal too. A question that has begun is finished,
  also if who asked is gone, and one that breaks off counts as a failure.
  Otherwise the breaker would stay half open for ever.
- No lock, permit or place that tenants share is held while a provider is asked.
- While a tenant's keys cannot be had, for whatever reason, a node that may ask
  providers asks the key group for them once a second at most, whoever needs them:
  all tenants use the same keyservers.
- At start, before a node serves anybody, all providers together get 30 s. What
  is missing then is caught up later. A provider that failed in that time is not
  asked again in it for the same configuration.
- An answer that took longer than it is good for is none.
- Keys that a node has serve reads and writes until their TTL is over. "Writes
  always require fresh validation" above is not built, for Internal keys
  neither. Nor is the jitter, nor the limit of ten, which the single question
  replaces.

**P9. When the tenant destroys its key at the provider,** no node opens anything
of it once the TTL is over, and a mount drops what it has 300 s after the last
good answer. That is the longer one of the two bounds in `I-CC12`, not its 30 s:
a deleted key, a withdrawn right and a dead network look alike (C3 in
`theorem.md`), so nobody is told that the keys are destroyed, and the tenant may
put things right.
- To withdraw the node's right instead, or to take its role away, has the same
  effect, later: see the tokens in P6.
- *It has to be followed by a shred in Kiseki* (D26a), by the tenant's admin or
  as break-glass. Until then a node that has not opened all of the tenant's log
  cannot know which chunks are still needed, and frees no small object and no
  orphan, of any tenant, and no system key can be retired. A gauge says for how
  long a node has been without some tenant's keys, and the log names the tenant.
  The same holds while a provider is away, and ends with it.
- No retention hold stops a tenant at its own provider, and Kiseki has no record
  of it. `I-K22` and ADR-010 speak of the shred in Kiseki.
- A shred in Kiseki works as for Internal keys. The command says that the
  provider's key is to be destroyed too. The keyservers erase the group's half
  (ADR-003, "Destroying the key"), but older backups of their data have it. Kiseki does not do that itself, against the table
  above: every storage node would need the right to, and one that was taken over
  could destroy the data of all those tenants.

**P10. Seen.** The tenant's admin asks any node: what is in force and since
when, and what that node's last question ended with. Logs name the tenant by id
and the kind of failure, and no address, name or token. Metrics count questions
by outcome, without a tenant.

**P11. Versions.** Every keyserver and every node has this version before the
first mark is set: an older keyserver cannot read the entry, and stops, and an
older node cannot read the record of P3, and its control plane stops. An older
node is not given the group's half where it would take it for the whole: the
answer for such a tenant has it in another field, and the old one is empty,
which an older node refuses. A new node refuses an answer with both, or with
halves and no configuration.

**Not built:** KMIP, AWS KMS, Azure, GCP and PKCS#11; the way from Internal keys
to a provider and back; a new share; a way to record the share of a tenant that
has keys again, if the control plane has lost it (its nodes would all have to lose
their disks, and with the record the names of all buckets go); keeping the derived
keys out of a node's memory, and what the provider's answer passes through in the
HTTP library; other logins than by certificate. The clients for AWS, Azure and GCP
that nothing called are deleted with the old one for Vault, which spoke plain
HTTP (#345).

*Tested against a real one (2027-01-01):* Vault 1.19 in a container
(`tests/vault/run.sh`): logging in by the name in the certificate, a revoked
certificate, keeping a share and opening it, associated data, a key that takes
none, a name that is not there, a new version of the key, taking tokens back, and
the destruction of the key.
Not OpenBao, no Vault Enterprise namespace, and no standby node.

## Consequences

- Adds `kiseki-kms` crate (or module within `kiseki-keymanager`)
- Tenant key Raft group added (separate from system key manager)
- Control plane gains KMS configuration endpoints
- Each storage node needs network access to tenant KMS endpoints
- KMIP requires custom protocol implementation (~1500 lines)
- PKCS#11 requires unsafe FFI (contained within cryptoki crate)
- Testing requires mock KMS servers (Vault dev mode, LocalStack,
  SoftHSM for PKCS#11)
