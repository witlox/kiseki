# Authentication

Kiseki's authentication model is layered. The primary mechanism is mTLS
with certificates signed by a Cluster CA. An optional second stage
through the tenant's own identity provider adds workload-level
authorization.

Authentication is what binds an operation to a tenant. Clause (N) of
[The Correctness Theorem](../architecture/theorem.md) depends on that
binding: a workload authorized for a tenant is a principal that may
cause the tenant's key to be used on its behalf (D10). Clause (A)
depends on it too, because audit records must name who acted. The
theorem's crypto axiom Ax-C also assumes that every link carrying
tenant data is authenticated and encrypted.

This page states the required design. Whether the shipped server meets
it is tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations),
in particular
[shipped surfaces that violate the theorem](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).
Deployment settings are in [Configuration](../admin/configuration.md).

---

## mTLS with Cluster CA (I-Auth1, I-K13)

The Cluster CA is managed by the cluster admin and is the trust root
for data-fabric authentication. Every participant in the data fabric
presents a certificate signed by it: storage nodes, gateways, clients
and stream processors.

### Certificate roles

```
Cluster CA (managed by cluster admin)
  |
  +-- Node certificates (per storage node)
  |
  +-- Admin and SRE certificates
  |     role carried in the certificate OU (ADR-025)
  |
  +-- Tenant certificates (per tenant)
        identify a client, gateway or stream processor
        as belonging to one tenant
```

The certificate OU carries the administrative roles (cluster admin, SRE)
that the gRPC authorization model checks (ADR-025). A tenant certificate
identifies its tenant; on the native path that identity is carried in a
SAN URI (see [SPIFFE SVID](#spiffe-svid-i-auth3)).

A tenant has three kinds of certificate:

- **Tenant admin:** the tenant SAN plus `OU=tenant-admin`. It makes
  `ControlService` tenant calls, shreds the tenant's keys
  (`ShredTenantKeys`), and answers a break-glass shred
  (`RespondTenantShred`). A shred needs a retention hold on regulated data
  first, see [Key Management](../admin/key-management.md#crypto-shred).
- **Workload:** the tenant SAN and no role OU. It has data access only,
  and `ControlService` treats it as an unknown caller.
- **Audit receiver:** the tenant SAN plus `OU=audit-receiver`, and a name (CN).
  The program that [fetches the tenant's audit records](../api/cli.md#operation-records)
  holds it. It can fetch and confirm these records and see how far that is. It
  has no data access, and can do nothing else that an admin can. **Issue none
  before every server is upgraded:** an older one takes it for a workload's. Written in any other way (`Audit-Receiver`), it is good for nothing.

### Properties

- **No real-time auth server on the data path** (I-Auth1, I-K13).
  Certificates are local credentials. Authentication is a TLS handshake,
  not an RPC to a central authority, so the data path has no
  latency-sensitive dependency on one.
- **Per-tenant certificates.** Each tenant's clients and gateways
  present certificates that identify the tenant. The storage layer
  validates the chain and extracts the tenant identity. A tenant
  certificate works with no control plane access (see the glossary
  entry *Tenant certificate*).
- **Post-quantum key exchange** (`A-R2`). Handshakes negotiate the
  hybrid group `X25519MLKEM768` in preference to classical ECDHE. This
  protects the session keys, not the certificates. See
  [Security model — post-quantum posture](model.md#post-quantum-posture).

### Revocation

On the native gateway path, a revoked certificate cannot establish a
new mTLS connection, which also invalidates every handle token bound to
it (I-NG17, proposed). Long-running streams are re-validated
periodically and torn down when their certificate is revoked
(`native-gateway.feature`, deferred). Every other mTLS listener
applies the same rule at handshake: a certificate the Cluster CA has
revoked is rejected (I-Auth1).

---

## SPIFFE SVID (I-Auth3)

SPIFFE/SPIRE is available as an alternative to raw mTLS certificate
management (I-Auth3). A SPIFFE ID names the tenant in I-NG21's canonical
pattern, `spiffe://kiseki/tenant/<org_id>`; projects and workloads below
the tenant are not encoded in it.

### Tenant identity in the SAN

On the native path, the tenant identity is a SAN URI of the form

```
spiffe://kiseki/tenant/<org_id>
```

and a request's `tenant_id` must equal the tenant derived from the SAN.
A mismatch is rejected before any gateway work runs (I-NG1, *Cert-SAN
tenant binding*). The SAN alone is forgery-resistant and the payload
alone is replay-vulnerable, so the cross-check makes both layers carry
the constraint.

### Canonical SAN form (I-NG1, I-NG21)

The SAN and the payload `tenant_id` are both canonicalized before the
byte-exact compare (glossary *Canonical SAN URI form*):

1. the scheme is lowercased;
2. the authority component is lowercased;
3. there is no trailing slash;
4. percent-encoding of unreserved characters is decoded (RFC 3986 §2.3);
5. the tenant-id segment is in Unicode NFC;
6. only ASCII is accepted; any non-ASCII byte rejects, which blocks IDN
   homograph attacks.

A certificate must carry **exactly one** SAN URI matching the canonical
tenant pattern. Zero or several matches are rejected. Non-kiseki SAN
URIs, such as DNS names for service-mesh interop, are ignored (I-NG21,
proposed).

### SPIRE integration

SPIRE handles certificate issuance and rotation:

1. The SPIRE Server acts as the Cluster CA, or delegates to it.
2. A SPIRE Agent runs on each node, storage and compute.
3. Workloads receive SVIDs through the Workload API.
4. Certificates rotate automatically.

Compared with raw mTLS, this gives automatic rotation, workload
attestation, and short-lived certificates that narrow the window of
compromise.

---

## S3 SigV4 authentication

The S3 gateway authenticates S3 API clients with AWS Signature
Version 4, which is part of the S3 stack's conformance target (ADR-023):

1. The S3 client signs each request with an access key and secret key.
2. The gateway validates the signature.
3. The access key maps to a tenant identity through the control plane. A short-lived key,
   given for a token of the tenant's own provider, says too who uses it
   ([Keys for a person or a job](../guide/s3-api.md#keys-for-a-person-or-a-job)).
4. Authorization then follows from that tenant identity, and from the rights of who asks.

A short-lived key is stored nowhere. What it stands for is sealed in its session token, with a
key that comes from the tenant's root key, so a tenant's sessions end when its key is
destroyed. The tenant's audit log has each one with the provider and the signing key that
vouched for it.

S3 traffic runs over HTTPS (`protocol-gateway.feature`). The client
sends plaintext over TLS, and the gateway encrypts before writing
(I-K2's client-edge scope).

---

## NFS authentication

- **Transport.** Both NFS listeners terminate NFS-over-TLS (RFC 9289)
  against the Cluster CA by default (I-PN7).
- **RPC credentials.** The NFS stack's conformance target includes
  `AUTH_NONE` and `AUTH_SYS` (RFC 1057; ADR-023).
- **AUTH_SYS decides nothing.** The numbers in it are what the client says
  of itself. A request has the identity that the client's certificate
  shows, if it was made from a token
  ([Who the client is](../guide/nfs-access.md#who-the-client-is)), or that of
  the Kerberos ticket that the call comes with
  ([Kerberos](../guide/nfs-access.md#kerberos-each-user-of-a-machine)), and
  none otherwise.
- **Kerberos (RPCSEC_GSS) says who, and never which tenant.** It counts only
  over TLS. The realm belongs to one of the tenant's identity providers, and
  the keys that open its tickets are sealed settings of the tenant.
- **Plaintext fallback (I-PN7).** It exists only when two independent
  opt-ins are both set. In that mode:
  - the layout TTL is halved;
  - the configuration is rejected if more than one tenant maps to the
    listener;
  - a security-downgrade audit event is emitted on every boot.
- **Outside the theorem.** A deployment that enables the fallback is
  outside the theorem, because tenant plaintext then crosses a link in
  the clear (Ax-C).

**Which tenant a request acts for (I-Auth5).** Every client-edge
request is attributed to exactly one tenant, from its authenticated
credential: the canonical SAN of the client's mTLS certificate (native
gateway; NFS-over-TLS with `xprtsec=mtls`), the pass in the certificate that an NFS client
made itself, or the SigV4 access key (S3).
A credential that maps to no tenant, or to more than one, is rejected.
A Kerberos ticket is none of these: it says who in the tenant asks, never which tenant.

---

## Second-stage authentication via tenant IdP (I-Auth2)

**Being built.** The tenant's admin can say which providers count
([`kiseki-admin identity-provider`](../api/cli.md#identity-provider)). The native API takes
their tokens, beside the tenant's certificate: over gRPC as `authorization: Bearer <token>`,
over framed TCP in a frame of its own (`show_token`). A token that does not hold is refused
with "unauthenticated". A mount sends the one in its token file
([Who the mount is](../guide/fuse-mount.md#who-the-mount-is)). S3 takes the short-lived keys
that are given for a token, and NFS a certificate that is made from one
([Who the client is](../guide/nfs-access.md#who-the-client-is)).

A provider changes its signing keys now and then. The tenant's admin takes the new ones with
`kiseki-admin identity-provider sync`, or the cluster fetches them from hosts that its operator
permits ([`KISEKI_IDP_FETCH_HOSTS`](../api/environment.md#identity-providers)). If a provider
is away, the last good set counts.

> **Warning — without a token nobody is told apart inside a tenant.** Every operation asks for
> rights that the tenant's admin sets
> ([`kiseki-admin rights`](../api/cli.md#rights)), but a request shows who makes it
> only with a token, or with a short-lived key or a certificate that was made from one. With
> an ordinary access key or a tenant's certificate alone, whoever has any
> credential of a tenant (an access key, a certificate, or a network connection where a
> surface has no TLS) has what the lists give `anyone`. Without a list a bucket is open to
> nobody, except on a server of a single node and to the first tenant of a cluster for
> development. A certificate for NFS is one identity for the whole machine; with Kerberos each
> user of a machine is told apart, if they come with a ticket
> ([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-26-nobody-is-told-apart-inside-a-tenant.md)).

Optional second-stage authentication validates workload identity
against the tenant admin's authorization, through the tenant's own IdP
or key manager. It adds "authorized by my tenant admin" on top of mTLS's
"belongs to this cluster" (glossary *Tenant identity provider*).

```
Workload
  |
  v
mTLS (Cluster CA)       -->  "This workload belongs to tenant X"
  |
  v
Tenant IdP (optional)   -->  "This workload is authorized by tenant X's admin"
```

1. The tenant admin configures their identity provider in the control
   plane.
2. Workloads obtain credentials from the tenant IdP.
3. On connection, the workload presents both its mTLS certificate and
   its IdP credential.
4. The storage node validates both.

The no-real-time-auth-server rule of I-K13 applies to the data path as a
whole.

---

## gRPC role-based authorization

After authentication, gRPC services enforce role-based authorization.
The role is taken from the caller's certificate (ADR-025).

### Roles

| Role | Authentication | Access |
|------|---------------|--------|
| Cluster admin | Certificate with admin OU, on the management network (I-Auth4) | StorageAdminService (all); ControlService system operations |
| SRE on-call | Certificate with SRE OU | StorageAdminService read-only: List*, Get*, Status, Health streams |
| SRE incident response | Certificate with SRE OU | SRE on-call, plus TriggerScrub and RepairChunk |
| Tenant admin | Tenant certificate (+ optional IdP) | ControlService tenant-scoped operations; tenant audit export |
| Workload | Tenant certificate (+ optional IdP) | Data-path services; WorkflowAdvisoryService |

### Authorization rules

- **StorageAdminService.** Cluster admin only. Tenant admins cannot call
  it: they see their own quotas and compliance tags, not pool health or
  device state (ADR-025, I-T4).
  As built (2026-12-17): with TLS configured, the service accepts only a
  client certificate whose subject has `OU=admin`, and records `CN=<cn>`
  as the admin identity in the audit log (I-A6). Since 2026-12-19 (D29f)
  the SRE roles above are built: `OU=sre-on-call` and
  `OU=sre-incident-response` reach only their closed RPC tables
  (`SRE_ON_CALL_RPCS`, `SRE_INCIDENT_RESPONSE_EXTRA_RPCS` in
  `kiseki-server/src/storage_admin.rs`), recorded as `CN=<cn> (<role>)`. A
  certificate with more than one role OU is refused.
  Before 2026-12-17 the service checked nothing, so any certificate the
  cluster CA signed could call it. Without TLS there is no check.
- **ControlService.** Every method checks its caller's role (since
  2026-12-19, D26a-ii):
  - **Cluster admin only:** creating and listing organizations, asking
    for access to a tenant, quotas, compliance tags, retention holds,
    peers, maintenance mode and flavors.
  - **Cluster admin, or the tenant itself:** creating projects,
    workloads and namespaces, and reading the organization. "The tenant
    itself" means a certificate whose single canonical
    `spiffe://kiseki/tenant/<uuid>` SAN names that org.
  - **The target tenant only:** approving or denying an access request.
    The cluster admin cannot approve its own access (I-T4).
  - An SRE certificate, or any other certificate, reaches none of them.
  - Tenant admin and workload certificates are not yet told apart:
    either counts as the tenant (D26a-ii, owed).
- **Data-path services.** Any authenticated workload of the tenant,
  scoped to the tenant's own data.
- **WorkflowAdvisoryService.** Any authenticated workload. Authorization
  is per operation, not per stream: every request and every message is
  checked against the tenant that declared the workflow, and against the
  end of the caller's certificate (I-WA3). Certificates name no workload,
  so all workloads of a tenant share its workflows.

### Cluster admin isolation (I-T4)

The cluster admin certificate grants infrastructure management. It does
**not** grant access to:

- tenant configuration;
- tenant audit logs;
- tenant data, read or write;
- tenant key material.

Access to tenant resources requires an explicit access request that the
tenant admin approves. The access and the approval are both recorded in
the audit log (I-A7).

---

## Client identity

### Client ID (native client)

Each native client process generates a `client_id` at startup (I-WA4):

- a CSPRNG draw of at least 128 bits;
- bound to the workload's mTLS identity at first use; later requests
  must present both, and an identity mismatch is rejected;
- never reused across processes; a restarted process generates a new
  one.

The client ID ties an operation stream to one process instance. It is
not a user identity and not a session token.

### Workflow reference

For advisory-enabled workloads, a workflow reference is attached to
data-path RPCs as the gRPC binary metadata entry
`x-kiseki-workflow-ref-bin` (`api-contracts.md`). It is an opaque
handle:

- generated with at least 128 bits of entropy;
- never reused within a workload;
- encodes no tenant-hierarchy information;
- verified against the caller's mTLS identity on every request (I-WA3,
  I-WA10).
