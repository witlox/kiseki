# The fabric TCP-framed listener accepted tenant certificates

**Status** (2027-01-02): **partly open.** The code is fixed (#427). Left: no invariant
says that the fabric takes only fabric certificates.

**Earlier status:** fixed in code (branch `fix/fabric-tcp-role`, 2026-12-19);
spec gap open (analyst).

**Found by:** an adversary review of the D29a-iii forwarding design,
2026-12-19. Confirmed by a failing test before the fix.

## What was wrong

- The default fabric transport is the TCP-framed listener (ADR-042
  §2.2). `runtime.rs` built its TLS with `listener_tls`, the generic
  config: any client certificate from the Cluster CA completes the
  handshake.
- `serve_connection` (`kiseki-chunk-cluster/src/peer/tcp_framed/server.rs`)
  checks no role after the handshake.
- A tenant certificate from the same CA could therefore call
  `PutFragment`, `GetFragment`, `DeleteFragment` and `HasFragment` on
  any node's fabric.
- The gRPC `ClusterChunkService` is protected by
  `fabric_san_interceptor`. The Raft listener requires the fabric role
  at the handshake. Only the default transport had neither check.

## Fix

- `fabric_listener_tls` builds the listener's config with
  `server_config_requiring_client_role(ROLE_FABRIC)`. The handshake now
  refuses any certificate without `spiffe://cluster/fabric/<id>`.
- Node certificates already carry that role, because the Raft listener
  requires it.
- Test: `the_fabric_tcp_listener_refuses_a_tenant_certificate`.
- Mutant: `verification/mutants/fabric-tcp-role.patch` restores the old
  config, and the test fails.

## Second defect, found by the fix's adversary review

- The runtime built every TCP-framed fabric peer in plaintext
  (`TcpFramedFabricPeer::new_lazy`). The TLS constructor `new_lazy_tls`
  had no caller.
- On any mTLS cluster on the default transport, peers therefore dialled
  plaintext into a TLS listener, so the cross-node TCP fabric was already
  partitioned. The BDD harness pins `KISEKI_FABRIC_TRANSPORT=grpc`, so
  no scenario touched this path.
- **Fix:** `fabric_peer_tls` builds the client config with
  `client_config_requiring_server_role(ROLE_FABRIC)`, and
  `tcp_fabric_peer` builds TLS peers whenever TLS is configured. Both
  runtime construction sites use it.
- **Test:** `a_runtime_built_tls_fabric_peer_reaches_a_tls_listener` (a
  real listener and a real peer; `has_fragment` answers over mTLS).
- **Mutant:** `verification/mutants/fabric-tcp-peer-tls.patch` forces a
  plaintext peer. The test fails, in 10 s.
- **Side finding:** a plaintext peer against the TLS listener hangs
  indefinitely, because the TCP-framed client sets no per-call timeout.
  Callers depend on their own deadlines. ~~Owed: a client-side call
  timeout.~~ **Fixed** (branch `parity/tcp-framed-timeout`,
  2026-12-19):
  - The 10 s connect bound now covers the TLS handshake too.
  - Writes and the response wait run under a 10 s call deadline, the
    gRPC fabric peer's `Endpoint::timeout`.
  - A timed-out request's pending entry is removed.
  - Tests:
    - `a_peer_that_never_answers_fails_the_call`;
    - `a_peer_that_never_completes_the_handshake_fails_the_connect`.
  - Mutants:
    - `fabric-tcp-call-timeout.patch`;
    - `fabric-tcp-handshake-timeout.patch`;
    - `fabric-tcp-pending-reap.patch`.
    Each fails its test.
- **Not run:** `docker-compose.3node-tls.yml` on the default transport,
  which should have shown the partition before the fix and should work
  after it.

## Still open

- **Spec gap (analyst):** no invariant says the inter-node fabric
  accepts only fabric-role peers. I-Auth1 and I-K13 describe tenant
  mTLS on the data fabric; the node-to-node rule exists only in the
  chunk-cluster design (D-1). A falsifiable invariant is owed.
- ~~**The fabric checks disagree.**~~ Fixed (branch
  `fix/fabric-san-exact`, 2026-12-19). `verify_fabric_san` now delegates
  to `roles::cluster_role_id`. Test: `only_an_exact_fabric_uri_is_a_fabric_identity`.
  Mutant: `fabric-san-exact.patch`, which restores the prefix match.
- **Node identity is not bound to cert identity:** neither the Raft
  listener nor the fabric checks tie the certificate's node id to the
  Raft member id. A drained or evicted node whose certificate is not
  revoked passes both. Whether eviction revokes the certificate was not
  checked.
