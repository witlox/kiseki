# Transport Layer

How data travels between clients and storage nodes, and between the nodes. **Everything that ships uses TCP, with TLS.** RDMA
over InfiniBand, RoCE or Slingshot is designed, and partly written, and no program uses it.

The native API has one contract: its calls, what they mean, and their errors. A *binding* carries that contract over one
wire protocol, and none changes a call or a type (ADR-042 §1–§2, I-NG27). S3 and NFS speak their own protocols; see
[Data Flow](data-flow.md).

---

## Bindings of the native API

| Binding | Wire | Port | State |
|---|---|---|---|
| **gRPC** | protobuf over HTTP/2 over TLS | 9100 | built. For programs of your own, and for standard tooling |
| **TCP-framed** | frames with a length, multiplexed by request id, over TLS | 9103 | built. A mount uses it, and it costs less than HTTP/2 |
| **ibverbs** | RDMA over InfiniBand and RoCEv2 | | designed (ADR-042 §2.3). There is no listener |
| **libfabric** | RDMA over Slingshot, by the `cxi` provider | | designed (ADR-042 §2.4). There is no listener |

A node probes at its start what it can offer, listens on each binding that works, and tells clients of them with
`GetTopology`. Two bindings on one address stop it.

[`KISEKI_NATIVE_TRANSPORT`](../reference/settings.md) restricts a node to one binding: `grpc`, `tcp`, or `auto`, the default. It also takes `ibverbs`, which
can serve nothing.

`kiseki-client mount` uses TCP-framed, at the addresses that it was given.

---

## Authentication

Every connection is mutual TLS 1.3 with certificates of the cluster's authority. No central service has to answer
before a request is served (I-K13, I-Auth1).

- The tenant is the URI `spiffe://kiseki/tenant/<id>` in the certificate. There must be exactly one (I-NG21).
- The `tenant_id` of a request must be that one, or it is refused before anything is done (I-NG1).
- A binding reads the certificate at its own place, and the calls see it through one interface (ADR-042 §5.1).
- The revocation list is read when a server starts, and checked when a connection begins. Open connections are not checked
  again. See [Authentication](../secure/authentication.md#revoking-a-certificate).

---

## The sealed link

Slingshot has no TLS, and its keys prove that a peer belongs to the cluster, not for which tenant it speaks. ADR-056
builds what such a link needs, apart from the card. **It is off by default, and has been run over TCP only, never on
Slingshot.**

It is for clients that [decrypt by themselves](../secure/model.md#native-client-encryption). Such a client asks over TLS for the keys of what it
reads, and gets with them a seal over each ciphertext and a ticket. It opens the other link with an envelope, which is checked
before anything is served (I-NG25) and has the client's certificates, the tenant, the time, the ticket, and a signature
over them. The ticket is good once, at one node.

Then the ciphertext comes, and nothing else. The client takes no piece that its seal does not fit. So somebody who can write to
that link can keep the client from its content, and can do no more. Limits on attempts, lengths and concurrent checks come before
the envelope is read (I-NG26).

Keys and plaintext never travel on such a link (I-NG29). That is how it meets the theorem's Ax-C.

---

## Links between the nodes

- **Raft.** One listener on each node for all shards, in frames with the shard's id (ADR-041).
- **Chunks.** Over frames of its own at the data port + 50, with gRPC (`ClusterChunkService`) as the other way.

Both take only certificates of storage nodes. No plaintext crosses them (I-K2).

---

## Who sees plaintext

A client that is authorized for a tenant gets plaintext by design (I-K2, clause (N)). For each bucket, ADR-042 §10 has two ways:

- **`ServerOnly`**, the default. The node decrypts, and sends plaintext over TLS.
- **`TrustedCompute`**. A client may ask for the sealed pieces and the key of each, and opens them itself. The tenant's
  admin has to allow it first, and then a cluster admin turns it on, because a shred cannot take back what a client has
  (I-NG6c).

Writes are sealed by the node in both cases.

---

## Invariants

| Invariant | What the transport layer provides |
|---|---|
| I-K2 | No plaintext payload between Kiseki components; plaintext only to an authorized client |
| I-K13, I-Auth1 | mTLS against the cluster's authority on every binding; no authentication server on the data path |
| I-Auth5 | Every request of a client maps to exactly one tenant |
| I-NG1, I-NG17, I-NG21 | The certificate's tenant is the request's; tokens are bound to it; exactly one tenant URI |
| I-NG25, I-NG26 | The envelope of the sealed link comes before any frame; limits before it is read |
| I-NG29 | A link without encryption carries tenant data only sealed |
| I-NG27 | One contract, several bindings |
