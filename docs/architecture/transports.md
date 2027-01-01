# Transport Layer

Kiseki separates *what* a native client may ask for from *how the bytes
travel*. The native gateway's **service contract** defines the verbs,
their semantics and the error taxonomy once; a **transport binding** maps
that contract onto one wire protocol. No binding redefines a verb or a
type (ADR-042 §1–§2, I-NG27).

This page covers the native data path and the links between Kiseki
nodes. Protocol gateways (S3, NFS, pNFS) speak their own wire protocols
over TLS; see [Data Flow](data-flow.md).

---

## Bindings

Four bindings are specified (ADR-042 §2):

| Binding | Wire | Authentication | Latency class |
|---|---|---|---|
| **gRPC/h2** | protobuf over HTTP/2 over TLS/TCP | mTLS | Standard |
| **TCP-framed** | length-prefixed postcard frames over TLS/TCP, multiplexed by request ID | mTLS | Low |
| **ibverbs** | RDMA send/recv for control, RDMA read/write for bulk payload (InfiniBand, RoCEv2) | mTLS over rdma-cm | RDMA |
| **libfabric** | tagged messages via OFI (Slingshot/Cassini via the `cxi` provider; generic `verbs`) | per provider, below | RDMA |

- **gRPC/h2** is the universal fallback. It is the binding for clients
  outside the HPC fabric and for compliance or audit deployments that
  want standard tooling (ADR-042 §2.1, §3.3).
- **TCP-framed** is the default on commodity datacenter networks. It has
  the same frame shape as the Raft transport (ADR-041) and avoids the
  HTTP/2 framing cost (ADR-042 §2.2).
- **ibverbs** and **libfabric** serve RDMA-capable fabrics. Inside
  libfabric, providers rank `cxi > verbs > sockets/tcp`. The `efa`
  provider is deferred (ADR-042 §2.4.3–§2.4.4).

---

## Runtime selection

Bindings are chosen at runtime from what the hardware and OS offer, not
at build time (ADR-042 Decision, §3).

**Server side** (ADR-042 §3.1). Startup runs three phases:

1. **Probe.** Each binding checks its own prerequisites and either
   reports itself available, with a latency class, or disqualifies
   itself. Probes run one at a time and are read-only. A system library
   is loaded only from a validated absolute path.
2. **Port-conflict check.** Two bindings on the same address is fatal.
3. **Listener spawn.** A binding that fails to spawn is dropped. The
   node fails to start only if no binding survives.

The node listens on every surviving binding and advertises them, per
node, in the topology.

**Client side** (ADR-042 §3.2, I-NG27). The client probes its own
environment and reads the topology from a seed node (ADR-008). It then
picks a binding **per edge**: each client-to-node connection takes the
highest latency class (`RDMA > Low > Standard`) that both ends support.
One session may use libfabric to some nodes and TCP-framed to others,
because the contract types are identical across bindings.

**Operator pin.** `KISEKI_NATIVE_TRANSPORT={grpc|tcp|ibverbs|libfabric|auto}`
pins one binding, for diagnosis or audit (ADR-042 §3.1, I-NG27). Pinning
a binding that cannot serve is an error, never a silent fallback.

**Failure.** If a binding's listener fails mid-flight, the node removes
it from its advertisement and bumps `topology_version`. It then restarts
the listener with backoff. Clients fall back to the next mutually
supported binding (ADR-042 §3.4, I-NG13). The class ranking is coarse
by design; ADR-042 §3.6 lists what it hides.

```mermaid
flowchart LR
    C["Native client<br/>local probe"] -->|"seed, then topology"| T["Topology<br/>bindings per node"]
    T --> S{"Per edge:<br/>best class both ends support"}
    S -->|"RDMA"| R["libfabric / ibverbs"]
    S -->|"Low"| F["TCP-framed"]
    S -->|"Standard"| G["gRPC/h2"]
```

---

## Authentication

Data-fabric authentication is mTLS with per-tenant certificates signed
by the **Cluster CA**. No real-time auth server sits on the data path
(I-K13, I-Auth1). SPIFFE/SPIRE is an alternative to raw mTLS (I-Auth3).
Every binding uses the same trust root, so operators manage one PKI
(ADR-042 §2.4.2, §5).

The tenant identity is the certificate's SAN URI
(`spiffe://kiseki/tenant/<org_id>`):

- The SAN is reduced to a **canonical form** (glossary: *Canonical SAN
  URI form*). A certificate must carry exactly one matching SAN
  (I-NG21).
- Each request's `tenant_id` must equal the canonical SAN byte for byte.
  A request that fails this check is rejected before any gateway work
  runs (I-NG1). Handle tokens are bound to the SAN that minted them
  (I-NG17).
- Each binding extracts the SAN at its own connection hook, and handlers
  read it through one interface (ADR-042 §5.1).

**Links without TLS.** Slingshot/Cassini auth-keys prove that a peer is a
cluster member, not which tenant it acts for, and cxi has no TLS. ADR-056
builds what such a link needs apart from the card: the *sealed link*.
Tested over TCP, never run on CXI.

A client that decrypts itself (`TrustedCompute`) asks over TLS for the
keys of what it reads. With them it gets a seal over each ciphertext and
a ticket. It opens the sealed link with a `CxiAttestationEnvelope`,
checked before anything is served (I-NG25, glossary: *CXI attestation
envelope*), which has:

- the certificate chain;
- the canonical SAN;
- the time;
- the ticket as its nonce, so that it is good once and at one node;
- a signature over them.

Then the ciphertext comes, and nothing else. The client takes no piece
that its seal does not fit, so who can write to the link can only keep
it from its content. Who shows no good ticket is turned away at once.
Four limits run before the envelope is read (I-NG26): attempts of a
source, lengths, a pause after failures, and a bounded pool for the
checks. A source is an address and the ticket's tenant.

**What the RDMA bindings carry (I-NG29).** Attestation authenticates a
cxi link; it does not encrypt it, and neither binding encrypts its
channel, and nor does a sealed link over TCP. So they carry tenant data only
as sealed envelopes: the sealed pieces of `TrustedCompute` reads and
server-to-server chunk traffic, never the keys of such pieces. A `ServerOnly` response carries plaintext, so it is served
only over gRPC/h2 or TCP-framed, both over TLS; a `ServerOnly` client on
an RDMA binding is moved to an encrypted binding or refused. This is how
the RDMA bindings meet the theorem's Ax-C.

**Revocation.** Each binding checks revocation (CRL/OCSP, ADR-023) when
a connection is established, and re-checks it periodically. A revoked
certificate's connections are closed (ADR-042 §5.5). A revoked
certificate cannot open a new connection, so its handle tokens become
unusable (I-NG17).

---

## Links between Kiseki nodes

- **Raft.** Each node has one listener that carries every shard group,
  in length-prefixed frames tagged with the shard ID (ADR-041,
  amending ADR-026). Peers authenticate with mTLS at the handshake
  (ADR-041 "What does NOT change").
- **Chunk fabric.** Fragment traffic between storage nodes
  (`ClusterChunkService`) is internal only. It runs over mTLS and is
  restricted to fabric-node identities (api-contracts.md).

No plaintext payload crosses any of these links (I-K2). Ax-C of
[The Correctness Theorem](theorem.md) assumes every link that carries
tenant data is authenticated and encrypted. Clause (N)'s adversaries
include the network observer (A-E4, theorem D10).

---

## Encryption boundary at the client edge

A client authorized for a tenant receives plaintext by design (I-K2,
theorem (N)). ADR-042 §10 defines two modes per namespace:

- **`crypto_boundary = ServerOnly`** (default). The server decrypts and
  returns plaintext over the binding's secured channel.
- **`crypto_boundary = TrustedCompute`**. A client may ask for
  sealed reads: the server answers the sealed pieces of an object and the
  DEK of each, over a binding whose channel is encrypted, and the client
  opens them. It gets no other key. This mode requires that the tenant's
  admin has set `crypto_shred_policy = best_effort`, and then a cluster
  admin turns it on (I-NG6c, ADR-042 §10.1). GPU-direct and zero-copy
  receive over the RDMA bindings would use it, with the keys asked for
  over an encrypted binding; that is not built.

---

## Observability

Contract-level metrics and audit events are the same on every binding
(I-NG7). Per-binding metrics cover connection counts, handshake failures
by reason, listener crashes, pins, and topology refreshes by reason
(ADR-042 §12.1).

---

## Invariant mapping

| Invariant | What the transport layer provides |
|---|---|
| I-K2 | No plaintext payload between Kiseki components; plaintext only to an authorized client |
| I-K13, I-Auth1 | mTLS against the Cluster CA on every binding; no auth server on the data path |
| I-Auth3 | SPIFFE SVIDs as the tenant identity, in I-NG21's canonical pattern |
| I-Auth5 | Every client-edge request maps to exactly one tenant |
| I-NG1, I-NG17, I-NG21 | Canonical SAN equals request tenant; tokens bound to SAN; exactly one tenant SAN |
| I-NG25, I-NG26 | cxi attestation before any frame; pre-auth DoS controls |
| I-NG29 | RDMA bindings carry tenant data only sealed; `ServerOnly` uses an encrypted binding |
| I-NG27 | Contract/binding split, runtime probe, per-edge selection, operator pin |

SAN canonicalization (I-Auth1, I-Auth3, I-NG1, I-NG17, I-NG21) is among
the mechanized kernels. I-K2 is stated in a protocol module. See
[Formal Verification](formal-verification.md). A proof covers the
predicate, not its callers.

Gaps between this design and the shipped code are tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations),
notably
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).
