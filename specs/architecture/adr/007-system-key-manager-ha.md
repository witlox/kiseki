# ADR-007: System Key Manager HA via Raft

**Status**: Accepted. Amended 2026-12-16 (key delivery, roles, log at rest).
**Date**: 2026-04-17
**Context**: I-K12, escalation point 7, B-ADV-3

## Decision

The system key manager is a dedicated Raft group (3 or 5 members) running
as `kiseki-keyserver` on dedicated nodes. It stores system master keys
(one per epoch). It derives nothing per chunk: DEKs are derived where data
is sealed or opened, from the master key and the object secret (ADR-003
Rev 2). Its durability is `I-K21`.

## Architecture

```
kiseki-keyserver (3-5 nodes, Raft)
  ├── Stores: system master keys (one per epoch, ~32 bytes each)
  ├── Derives: nothing per chunk. Storage nodes derive sys_key and the
  │            DEK locally (ADR-003 Rev 2); the DEK also needs the
  │            tenant-wrapped object secret
  ├── Manages: epoch lifecycle (create, rotate, retain, destroy)
  └── Audits: all key events to audit log
```

## Rationale

- System key manager is the highest-severity SPOF (P0 if unavailable)
- Must be at least as available as the Log
- Raft provides consensus + replication + leader election
- Separate from shard Raft groups (independent failure domain)
- Dedicated nodes: key material never co-located with tenant data
- Master key storage is trivial (epochs × 32 bytes)
- DEK derivation is stateless and fast (HKDF, ~microseconds)

## Deployment

- 3 nodes for standard deployments, 5 for high-criticality
- Dedicated hardware (or at minimum, dedicated processes on control-plane nodes)
- Key material in memory only (mlock'd, guard pages)
- On-disk: Raft log + snapshot of epoch state (encrypted with node-local key)

## Consequences

- Adds a deployment component (`kiseki-keyserver`)
- Key manager must be deployed and healthy before any data operations
- Cross-site: each site has its own system key manager (federation doesn't
  share system keys — only tenant keys cross sites via tenant KMS)

## Amendment (2026-12-16) — key delivery, roles, and the log at rest

GH #109 builds this ADR. The original text left four things open; the
owner decided them on 2026-12-16 and they are settled here.

1. **Delivery channel.** ADR-003 already decides that the keyserver
   "Serves: master_key to authenticated kiseki-server processes". The
   channel is `KeyManagerService.FetchMasterKey` over **mTLS only**.
   There is no plaintext listener, and no other bootstrap channel.
2. **Roles, not just the CA.** A cluster CA signature says a certificate
   belongs to the cluster, not what it may do. Intra-cluster certificates
   name their role in a SPIFFE URI SAN, `spiffe://cluster/<role>/<id>`:
   - `FetchMasterKey` returns key material only to `fabric` (storage
     node) certificates;
   - `RotateSystemKey` is `keyserver`-only, so a storage node can never
     rotate;
   - `CurrentEpoch` and `Health` admit either role;
   - the group's Raft traffic requires `keyserver` on **both** ends of
     the handshake. Inbound, a storage node cannot speak the group's
     Raft. Outbound, a leader never replicates keys to a peer that is not
     a keyserver, even one answering at a member's address.
   Tenant (`org`) and role-less certificates get nothing.
3. **The log at rest.** "Encrypted with node-local key" means every record
   of the group's Raft log (entries, vote, commit markers) is sealed
   with AES-256-GCM under a key derived (HKDF) from the node's identity
   and member id, bound by AAD to its slot. A store refuses unsealed
   records. The group **never snapshots**: its state machine is in
   memory, and a snapshot followed by a log purge would lose epochs on
   restart (I-K21). One entry per rotation keeps the log small.
4. **No plaintext, no in-memory mode.** A multi-member group without mTLS,
   a keyserver without a data directory or node identity, and a keyserver
   whose own certificate lacks the `keyserver` role all refuse to start.
5. **Key operations are recorded first** (I-A7, amended 2026-12-22). The
   keyserver commits a `requested` record to the storage cluster's audit
   log (`ForwardAuditEvent`, ADR-025) before a rotation, a shred or a
   break-glass step, and refuses the operation if it cannot. A tenant's
   objection to a break-glass shred takes effect first and is recorded
   after: it can only prevent a destruction, and refusing it during an
   audit outage would let the shred run. A keyserver
   under the production profile with no audit address refuses to start
   (ADR-057 §3). A storage node's own `KeyManagerService` refuses
   `RotateSystemKey`.

Not decided here: KMS- or HSM-backed sealing instead of the node-local key
(GH #347), and follower forwarding of writes (a follower returns
`Unavailable` for `RotateSystemKey`).
