Feature: Native Gateway Data Service — gRPC data-plane for native clients
  The native gateway data service exposes the data-plane operations
  (Read/Write/Delete/Lookup/streaming variants) directly via tonic on
  the data-path port (KISEKI_DATA_ADDR). Native clients (kiseki-client
  Rust SDK, eventually FUSE, Python, C/C++ FFI) reach the gateway
  without the S3 HTTP / NFS RPC / FUSE kernel hop.

  Two parallel verb families share the same service:
  - Object-flavored verbs operate on composition_id / name with
    commit-on-close semantics.
  - POSIX-flavored verbs operate on inode handles with
    partial-visible-on-fsync semantics, on a strict superset of the
    FUSE POSIX subset (ADR-013).

  Background:
    Given a Kiseki cluster with tenant "org-pharma"
    And tenant "org-pharma" has a client mTLS cert with SAN URI "spiffe://kiseki/tenant/org-pharma"
    And namespace "trials" registered in tenant "org-pharma"
    And the cluster's data-path gRPC port serves GatewayDataService
    And native client "client-a" is configured with the tenant cert and the cluster's fabric discovery seed addresses

  # --- Authentication and tenant binding (I-NG1) ---

  @native @auth
  Scenario: Native PUT — cert SAN matches payload tenant_id
    When client-a sends a native Write with payload tenant_id="org-pharma" and namespace_id="trials"
    Then the proto-handler validates the SAN URI carries "spiffe://kiseki/tenant/org-pharma"
    And the SAN-derived tenant matches the payload tenant_id
    And the request proceeds to the gateway
    And the write completes successfully

  @native @auth
  Scenario: Native PUT — cert SAN does NOT match payload tenant_id
    Given client-a's cert SAN URI is "spiffe://kiseki/tenant/org-pharma"
    When client-a sends a native Write with payload tenant_id="org-bank"
    Then the proto-handler rejects the request with PermissionDenied at the boundary
    And no gateway work runs (no audit event for the gateway op, but a security-failure audit event IS emitted)
    And the rejection happens before any composition or chunk lookup

  # --- Object-flavored writes (I-NG2) ---

  # I-T1: the verified tenant kernel decides the gateway's ownership check.
  # The owner reads first, so the chunk is warm in the decrypt cache (keyed
  # by chunk id alone) and the ownership check is the only barrier left.
  @native @auth @lemma:I-T1
  Scenario: Native GET — another tenant cannot read an object by its composition id
    When client-a sends a native Write with payload tenant_id="org-pharma" and namespace_id="trials"
    And client-a reads the object back as tenant "org-pharma" and gets its data
    Given tenant "org-rival" has native client "client-b" with its own tenant cert
    When client-b asks for client-a's object by its composition id as tenant "org-rival"
    Then client-b is told that there is no such object
    And tenant "org-pharma" reads the object over S3
    And tenant "org-rival" cannot read the object over S3
    And the NFS and pNFS DS listeners admit tenant "org-pharma"'s certificate
    And the NFS and pNFS DS listeners refuse tenant "org-rival"'s certificate

  # The shipped client on a cluster that has TLS. Its certificate says which
  # tenant it mounts. Without one it gets nothing, and it never tries again
  # without TLS (crates/kiseki-client/tests/native_tls.rs).
  # Mutants: verification/mutants/I-Auth1-mount-ignores-its-certificate.patch
  # and I-T1-mount-is-always-the-first-tenants.patch.
  @native @auth @integration @lemma:I-Auth1
  Scenario: A client mounts a cluster that has TLS as the tenant of its certificate (I-Auth1, I-T1)
    Given a client mount with the certificate of the tenant that owns the bucket
    When a program writes a file on the mount and reads it back
    Then a client without a certificate cannot mount
    And a client mount with another tenant's certificate finds no such bucket

  @native @objects
  Scenario: Native object PUT — small payload (≤ inline threshold)
    Given the inline threshold is 8 KiB
    When client-a sends a unary Write of 4 KiB to namespace "trials" with idempotency_key="put-001"
    Then the request is a single unary gRPC call (no streaming)
    And the server returns Ok with the new composition_id
    And a follow-up native Read returns the same 4 KiB

  @native @objects
  Scenario: Native object PUT — streaming payload, commit-on-close
    Given the inline threshold is 8 KiB and per-stream cap is 64 MiB
    When client-a opens a streaming Write of 16 MiB
    And streams the 16 MiB across multiple gRPC frames
    And calls CommitStream
    Then the server returns Ok with the new composition_id
    And readers can fetch the object only after CommitStream returned Ok
    And no reader observed any partial state during the stream

  # A stream that ends before its Commit (I-NG2): kiseki-gateway/tests/native_objects.rs
  # (an_object_without_its_commit_is_never_there).

  @native @objects @deferred-feature
  # Per-tenant idempotency-key dedup window is an ADR-042 Phase 4
  # follow-up; the server doesn't yet maintain the window state.
  # Step impl panics with a TODO; tag skips the scenario in BDD lanes
  # until the implementation lands. Pin the contract here so the
  # behavior is documented + the test goes green automatically once
  # the dedup window ships.
  Scenario: Native object PUT — retry with the same idempotency_key
    When client-a writes 4 KiB to "trials/checkpoint.pt" with idempotency_key="ck-42" and the response is lost in transit
    And client-a retries with the same idempotency_key="ck-42" within 5 minutes
    Then the server recognizes the duplicate
    And returns the original composition_id, not a new one
    And the chunk store sees only one underlying write

  # --- POSIX-flavored writes (I-NG3) ---

  # A read on the same server finds what is not synced yet: the server syncs it
  # before it answers. Another protocol reads what is stored.
  @native @posix
  Scenario: Native POSIX write — visible to all once it is synced
    When client-a creates the file "run.log" in "trials"
    And client-a writes 4 KiB at offset 0 of "run.log"
    And client-a writes 4 KiB at offset 4096 of "run.log"
    Then an S3 client reads 0 bytes of "run.log"
    When client-a syncs "run.log"
    Then an S3 client reads 8192 bytes of "run.log"
    And client-a reads the 8 KiB back

  @native @posix @auth @lemma:I-T1
  Scenario: Native POSIX verbs — another tenant finds nothing
    Given client-a has a file "src/file" and a directory "dst" in "trials"
    And tenant "org-rival" has native client "client-b" with its own tenant cert
    Then client-b finds, reads, changes and removes nothing in "trials"
    And client-a still has the file "src/file"

  @native @posix
  Scenario: Native POSIX rename within shard — atomic
    Given client-a has a file "src/file" and a directory "dst" in "trials"
    When client-a renames "src/file" to "dst/file" and back 10 times while an S3 client lists "trials"
    Then each listing has exactly one of the two names
    And the file is the same node under either name

  # Across shards (EXDEV, I-NG4 honors I-L8) is a crate test: this cluster has
  # one node and one shard, `several_shards.rs::the_native_rename_says_exdev`.

  # --- Leases on files (I-NG10, I-NG12, I-NG18; ADR-042 §9.1) ---
  #
  # On three servers, for the lease is in the log of the file's shard and nowhere else. The
  # clients are at two servers, neither of which leads the shard. Twelve files, so that a split
  # takes some of them. Their merge, a leader that counts anew, and each verb: `leases_tests.rs`
  # of kiseki-log, `leases.rs` of kiseki-gateway. Mutants: I-NG12, I-NG12-*, I-NG10-*.

  @native @posix @integration @multi-node @cross-node
  Scenario: Who has lost a lease on a file changes nothing any more (I-NG12)
    Given a 3-node kiseki cluster of its own for split routing
    And a 1-shard namespace "leases-cut-off" with leaders distributed across the cluster
    When a client takes a lease on each of 12 files, writes to them, and is cut off before it stores that
    And a client of another server takes the leases when their time is over, writes to the files, and stores that
    Then nothing that the first client stores or writes is taken, and every server has what the second one wrote
    And a lease that is renewed at one server keeps its token, and when it is given back another server gives a greater one

  @native @posix @integration @multi-node @cross-node
  Scenario: Leases on files outlast the leader (I-NG12)
    Given a 3-node kiseki cluster of its own for split routing
    And a 1-shard namespace "leases-leader" with leaders distributed across the cluster
    When a client takes a lease on each of 12 files, writes to them, and is cut off before it stores that
    And the leader of the namespace's shard is killed
    And a client of another server takes the leases when their time is over, writes to the files, and stores that
    Then nothing that the first client stores or writes is taken, and every server has what the second one wrote
    And the killed node is restarted and rejoins the cluster

  @native @posix @integration @multi-node @cross-node @shard-mgmt
  Scenario: Leases go with their files when a shard is split (I-NG12)
    Given a 3-node kiseki cluster of its own for split routing
    And a 1-shard namespace "leases-split" with leaders distributed across the cluster
    When a client takes a lease on each of 12 files, writes to them, and is cut off before it stores that
    And the admin splits the namespace's shard
    And a client of another server takes the leases when their time is over, writes to the files, and stores that
    Then nothing that the first client stores or writes is taken, and every server has what the second one wrote

  @native @posix @audit @integration @multi-node
  Scenario: The record of a change says the lease that it was made under (I-NG12)
    Given a 3-node mTLS kiseki cluster of its own
    When anyone of the tenant that NFS serves may do everything
    And a client writes to a file under a lease, gives the lease back, and writes once more
    Then within 60 seconds the tenant's admin finds the first write on record as done and what came later as failed, both with the token

  # --- Hybrid leader routing (I-NG8) ---

  # Not built: the client library can judge this (kiseki-client/src/native), and nothing
  # asks it: a client talks to the node that it was given, and that node sends a write on
  # to the leader.
  @native @routing @deferred-feature
  Scenario: Native client dials shard leader directly (steady state)
    Given client-a's topology cache identifies shard S1's leader as node-2
    When client-a sends a Write to namespace "trials" routed to shard S1
    Then client-a opens a connection to node-2 directly
    And the request commits in one hop (no proxy)

  # Not built: the client library can judge this (kiseki-client/src/native), and nothing
  # asks it: a client talks to the node that it was given, and that node sends a write on
  # to the leader.
  @native @routing @deferred-feature
  Scenario: Native client receives NotLeader and refreshes topology
    Given client-a's topology cache says shard S1's leader is node-2
    But the leader has actually migrated to node-3
    When client-a sends a Write to node-2
    Then node-2 responds with NotLeader{leader=node-3} (one round-trip cost paid by the client)
    And client-a's topology cache is refreshed to identify node-3 as leader
    And client-a re-issues the Write to node-3
    And the Write commits successfully

  # --- Streaming boundary (I-NG9) ---

  @native @streaming @deferred-feature
  Scenario: Native Write — payload above per-stream cap goes multipart
    Given the per-stream cap is 64 MiB
    When client-a needs to write 200 MiB
    Then the client opens a multipart session with InitMultipart
    And uploads 4 parts via PutPart (50 MiB each)
    And finalizes via CompleteMultipart
    And the object becomes visible only after CompleteMultipart returns Ok

  # --- Encryption boundary (I-NG6) ---

  # I-NG6c, ADR-042 §10.1. The nodes decrypt, unless two admins said otherwise of a bucket: the
  # tenant's own, that a key which a client has may outlive a shred, and after that one of the
  # cluster. Then the client gets the keys of the chunks that it may read, and of no others.
  # Mutants: verification/mutants/I-NG6c.patch (the proven function is satisfied without the
  # tenant's admin) and I-NG6c-not-asked.patch (a node gives keys without asking the setting).
  @native @encryption @trusted-compute @integration @multi-node @cross-node
  Scenario: Clients decrypt what they read once both admins have allowed it, and not before (I-NG6c)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with a bucket
    And an object in it that was uploaded in parts
    Then every node gives its content, and no node gives a client its keys
    When a cluster admin turns keys for clients on before the tenant's admin has accepted it, that is refused
    And the tenant's admin accepts it, and the cluster admin turns it on
    Then a client decrypts the object itself, from every node
    And one that may not read it gets nothing from any node
    When the tenant's admin takes that back
    Then no node gives a client its keys any more, and every node still gives the content
    And the tenant's records say who was given keys, and its audit trail who allowed it

  # Mutant: verification/mutants/I-NG6c-tag-not-asked.patch (the tags of the tenant's other
  # buckets are not looked at).
  @native @encryption @trusted-compute @integration @multi-node @cross-node
  Scenario: No client of a tenant to which HIPAA applies anywhere gets keys (I-NG6c)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with two buckets, one of them tagged HIPAA
    Then keys for clients cannot be turned on in either of them

  # --- Audit (I-NG7) ---

  @native @audit @deferred-feature
  Scenario: Native data op — audit event uses cert SAN as principal
    When client-a sends a native Write to namespace "trials"
    Then the audit pipeline emits an event with principal="spiffe://kiseki/tenant/org-pharma" tenant_id="org-pharma" namespace_id="trials" workflow_ref=<the workflow_ref carried in the request>
    And the event is shape-identical to S3 / NFS / FUSE audit events for the same logical op

  # --- Performance witness (A-NG11) ---

  @native @perf @smoke @deferred-feature
  Scenario: Native object 64 KiB GET — per-node throughput target
    Given a single-node cluster with the native gateway data service
    And the in-process gateway floor measurement (graduation gate, A-NG11) sustained 114 995 op/s on this hardware (≥100 000 threshold cleared 2026-05-05)
    When kiseki-profile drives 16 concurrent clients issuing 64 KiB native Reads against pre-warmed objects for 30 seconds
    Then the sustained throughput is at least 80 000 op/s
    And the p99 latency is below 10 ms
    And the error rate is below 0.01% (≤ ~1 in 10 000 ops)

  @native @perf @smoke @deferred-feature
  Scenario: Native object 64 KiB PUT — per-node throughput target
    Given a single-node cluster with the native gateway data service
    And the in-process gateway floor for 64 KiB PUT was measured at 20 089 op/s on this hardware (the gateway-internal write path is the binder, not the protocol layer)
    When kiseki-profile drives 16 concurrent clients issuing 64 KiB native Writes for 30 seconds
    Then the sustained throughput is at least 14 000 op/s (the in-process PUT floor × 0.7 gRPC tax)
    And the p99 latency is below 10 ms
    And the error rate is below 0.01% (≤ ~1 in 10 000 ops)
    # Higher PUT throughput requires gateway-internal-write-path
    # work outside ADR-042's scope (composition store hot path,
    # AEAD seal cost, chunk-id HMAC). Tracked as a follow-up.

  # --- F-H3 SAN URI canonicalization near-miss (I-NG1) ---

  @native @auth
  Scenario Outline: Native PUT — SAN URI near-miss is rejected
    Given client-a's cert SAN URI is "<actual_san>"
    When client-a sends a native Write with payload tenant_id="<payload_tenant>"
    Then the proto-handler rejects the request with PermissionDenied{san_canonicalization_mismatch}

    Examples:
      | actual_san                                     | payload_tenant     | rejection_reason             |
      | spiffe://kiseki/tenant/org-pharma/             | org-pharma         | trailing slash               |
      | SPIFFE://kiseki/tenant/org-pharma              | org-pharma         | scheme not lowercased        |
      | spiffe://Kiseki/tenant/org-pharma              | org-pharma         | authority not lowercased     |
      | spiffe://кiseki/tenant/org-pharma              | org-pharma         | non-ASCII (Cyrillic к)       |
      | spiffe://kiseki/tenant/org%2Dpharma            | org-pharma         | percent-encoded unreserved   |
      | spiffe://kiseki/tenant/org-pharma              | org-pharma/        | payload tenant trailing slash|

  # --- I-NG11 concurrent stream cap ---

  @native @resource-limits @deferred-feature
  Scenario: Per-tenant concurrent stream cap enforced at proto boundary
    Given the per-tenant concurrent-stream cap for "org-pharma" is 256
    And client-a already has 256 in-flight streaming Writes open
    When client-a issues a 257th OpenStream
    Then the server rejects with ResourceExhausted{native_concurrent_stream_cap} BEFORE allocating any server-side staging buffer (I-NG11)
    And the rejection emits a security-failure audit event (I-NG7)
    When one of the in-flight streams completes via CommitStream
    Then the next OpenStream succeeds (cap counter decremented)

  # --- I-NG13 topology_version push-based invalidation ---

  @native @routing
  Scenario: Topology cache refreshed on topology_version mismatch
    Given client-a's cached topology_version is 100
    And the cluster topology_version has advanced to 101 due to a leader change for shard S2
    When client-a sends a native Read whose response trailing metadata carries topology_version=101
    Then client-a refreshes its topology cache before the next Write (push-based, no waiting for the 30 s TTL)

  # --- I-NG14 lease + drain interaction ---
  #
  # A drain waits for no lease: it is in the log, and goes with the shard. A leader that drains
  # gives none that would outlast its window: `leasing.rs`, `a_node_that_goes_gives_no_lease_that_outlasts_it`.

  # --- F-NG8 cert revocation mid-session (A-NG17) ---

  @native @auth @deferred-feature
  Scenario: Long-running stream torn down on cert revocation
    Given client-a is in the middle of a 60 MiB streaming Write (stream open for 45 seconds, halfway through)
    And the cluster's CRL is updated to revoke client-a's cert
    When the server's periodic cert re-validation runs (default 60 s)
    Then the server tears down the stream with Unauthenticated{reason=cert_revoked}
    And the partial stream state is reclaimed within the idempotency-key dedup window
    And no commit-on-close visibility leak occurs

  # --- A-NG18 clock skew bound ---

  @native @posix @clock @observability @deferred-feature
  Scenario: Clock skew exceeds tolerance — alarm raised
    Given client-a's clock is 30 seconds ahead of the cluster's clocks
    When client-a issues any native op
    Then the metric kiseki_clock_skew_seconds exceeds the alarm threshold (5s) and an operator alert fires
    And the op itself proceeds (correctness preserved by the existing time invariants and clock-quality observability)

  # --- ADR-042 round-1 + round-2 + round-3 binding-rewrite scenarios ---
  # Closes the gate-1 fault-injection BDD coverage gap (R3-O3) and
  # asserts the contract/binding architecture's runtime behavior.

  @native @binding-probe
  Scenario: Binding probe timeout falls back to next-best binding
    Given the kiseki-server is configured with KISEKI_NATIVE_PROBE_TIMEOUT_MS=10
    And the host has libibverbs installed but `/sys/class/infiniband/*` is artificially blocked
    When the server starts and runs phase-1 probes
    Then the ibverbs binding self-disqualifies with Unavailable{reason="no usable port"}
    And the startup banner enumerates: tcp-framed (Available), grpc-h2 (Available), ibverbs (Unavailable), libfabric (per host)
    And the server starts successfully with at least one binding listening

  @native @binding-probe
  Scenario: All bindings fail probe — server exits cleanly
    Given the kiseki-server is started with no listen addresses configured for any binding
    When the server runs phase-3 listener-spawn
    Then the server exits with code 3 and the message indicates no bindings could spawn

  @native @binding-restart
  Scenario: Binding listener crashes mid-flight — clients drain gracefully
    Given a healthy native client with open connections on tcp-framed and grpc-h2 to node-2
    And client-a has 3 in-flight requests on the tcp-framed connection
    When the tcp-framed listener on node-2 panics
    Then the runtime emits kiseki_native_binding_listener_crashed_total{binding="tcp-framed"} and bumps topology_version
    And the client observes the topology change on the next response trailer
    And the client opens a new grpc-h2 connection to node-2 for new work
    And the 3 in-flight tcp-framed requests run to completion within KISEKI_NATIVE_DRAIN_BUDGET_MS
    And kiseki_native_client_binding_drain_total{binding="tcp-framed", reason="listener_crashed"} increments by 1

  # Not built: a listener that ends is logged, and stays away until the node starts again.
  @native @binding-restart @deferred-feature
  Scenario: Backoff-restart restores binding after crash
    Given the tcp-framed binding crashed and entered backoff
    When the runtime's backoff-restart timer fires (default 5 s)
    And the listener spawn succeeds
    Then topology_version bumps and the new endpoint is advertised
    And clients eventually re-establish tcp-framed connections to node-2

  # Not built: nothing asks the topology cache of the client library.
  @native @topology @deferred-feature
  Scenario: Topology version regress falls back to TTL safety net
    Given the cluster manually publishes a regressed topology_version (operator error simulation)
    When the client polls or sees the regressed version on a response trailer
    Then the client refuses the regression and continues with its highest-seen version
    And after 30 s the TopologyCache TTL fires and the client refreshes regardless

  # Not built: nothing asks `select_for_edge` of the client library, and no server listens
  # on libfabric.
  @native @routing @deferred-feature
  Scenario: Per-edge selection — heterogeneous binding cluster
    Given a 4-node cluster where node-1 + node-2 advertise libfabric/cxi + tcp-framed + grpc-h2
    And node-3 + node-4 advertise tcp-framed + grpc-h2 only
    And the local client environment has libfabric/cxi available
    When the client opens connections to all four nodes for a multi-node operation
    Then the client uses libfabric/cxi for node-1 + node-2
    And the client uses tcp-framed for node-3 + node-4 (next-best mutually-supported)
    And request_id + idempotency_key carry across the binding boundary within the same operation

  @native @drain @deferred-feature
  Scenario: Graceful release window allows straggler in-flight work
    Given node-2 has quiesced (drain_state.accepts_new_work flips false → true for the graceful-release window)
    And client-c has a stale topology that still routes to node-2
    When client-c issues a lease-bound write within KISEKI_NATIVE_DRAIN_GRACEFUL_RELEASE_MS
    Then the server accepts the write (briefly) until the window closes
    And after the window, node-2 transitions to Evicted and bindings advertise empty

  # I-NG25, I-NG26, ADR-056: what the client decrypts itself may come over a link without TLS, as
  # CXI is one. It is sealed, and a node gives it for a ticket that it gave over TLS with the keys,
  # once, to the tenant that asked. Tested over TCP, and never run on CXI.
  # Mutants: verification/mutants/I-NG26.patch (the proven function is the other way round) and
  # I-NG25-any-tenant.patch (a ticket is good for every tenant of the cluster).
  @native @binding-cxi @attestation @encryption @trusted-compute @integration @multi-node @cross-node
  Scenario: Sealed content comes over a link without TLS, once, to the tenant that has its keys (I-NG25)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with a bucket
    And an object in it that was uploaded in parts
    And both admins allow its clients to have keys
    Then a client gets the object over the sealed link of every node
    And a ticket gets sealed content once, and nothing for another tenant

  # Mutant: verification/mutants/I-NG26-failures-not-counted.patch.
  @native @binding-cxi @attestation @integration @multi-node @cross-node
  Scenario: Who cannot prove the tenant costs a node little, and shuts nobody else out (I-NG26)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with a bucket
    And an object in it that was uploaded in parts
    And both admins allow its clients to have keys
    When one host shows a ticket with false signatures until it is not listened to any more
    Then the tenant's clients on other hosts are still served, and so is that host by another node
    And a first message that is too long is refused before it has come
