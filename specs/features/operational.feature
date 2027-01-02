Feature: Operational — Integrity monitoring, schema versioning, compression, observability
  Cross-cutting operational concerns that span multiple bounded contexts.

  Background:
    Given a Kiseki cluster with 5 storage nodes
    And tenant "org-pharma" with compliance tags [HIPAA, GDPR]
    And system key manager healthy at epoch 3

  # --- Runtime integrity monitor (ADR-018, I-O7) ---

  # A debugger that is attached to a server, and one that holds it, are seen in
  # `kiseki-crypto/tests/onlookers.rs`, on a process that lets it: a running server refuses it,
  # except to root. Who is told is shown in `kiseki-server/src/integrity.rs`. That a keyserver's
  # memory is closed is shown in `keyserver_binary.rs`, and that it tells in `keyserver.rs`.
  # Mutants: verification/mutants/I-O7-memory-stays-open.patch, I-O7-not-recorded.patch.
  @integration @multi-node
  Scenario: Nobody else reads a server's memory, and a library from outside is on record
    Given a 3-node kiseki cluster whose second node was started with a library from outside
    Then no other program of their user can read the memory of the servers
    And the cluster's audit log says once that the second node runs a library from outside
    And only the second node's metrics show it

  # --- Schema versioning (ADR-004) ---

  # Not built: no program reads or writes a format version in a delta (`check_version` in
  # kiseki-common/src/versioning.rs has no caller), and nothing runs two versions of the
  # server together.
  @library @deferred-feature
  Scenario: Rolling upgrade — mixed version cluster
    Given nodes [1, 2, 3] are running kiseki-server v1.0 (format version 1)
    When node 1 is upgraded to v1.1 (supports format versions [1, 2])
    Then node 1 reads format v1 deltas from other nodes
    And node 1 writes format v1 deltas (not v2, until all nodes upgraded)
    And Raft replication works across mixed versions
    And after all nodes upgraded: writers switch to format v2

  # --- Compression (I-K14) ---

  # @unit scenarios moved to crate-level unit tests:
  # "Compressed chunk round-trip" → kiseki-crypto/src/compress.rs::a_piece_comes_back_as_it_was
  # A tenant that turns it on: multi-node-raft.feature, "A tenant has its data compressed"

  # --- Audit GC safety valve (ADR-009 revised, I-A5) ---

  # @unit scenarios moved to crate-level unit tests:
  # (No GC waits for an export, so there is no valve: I-A5 as amended 2026-12-29.)
  # "Audit backpressure mode" → kiseki-audit/src/event.rs::audit_backpressure_tenant_scoped (its throttle half; the rule is proven by `inplace_audit_policy_kernel`)
  # "Audit backpressure does not affect other tenants" → kiseki-audit/src/event.rs::audit_backpressure_tenant_scoped

  # --- Retention hold auto-creation (ADR-010) ---

  # @unit scenarios moved to crate-level unit tests:
  # "HIPAA namespace auto-creates retention hold" → kiseki-audit/src/event.rs::hipaa_auto_retention_hold
  # "Crypto-shred with force override" → kiseki-audit/src/event.rs::crypto_shred_force_override_audited

  # --- Crypto-shred invalidation broadcast (ADR-011, I-K15) ---

  # Not built: nothing is broadcast. A shred takes effect when a cached key reaches its
  # limit (I-K15, in key-management.feature).
  @library @deferred-feature
  Scenario: Crypto-shred triggers invalidation broadcast
    Given gateways [gw-1, gw-2] and stream processors [sp-1, sp-2] cache "org-pharma" KEK
    When crypto-shred is executed for "org-pharma"
    Then an invalidation broadcast is sent to [gw-1, gw-2, sp-1, sp-2]
    And components receiving the broadcast immediately purge cached KEK
    And crypto-shred returns success after KEK destruction + broadcast
    And it does NOT wait for all acknowledgments

  # "Unreachable component — TTL expires naturally" is in key-management.feature, on real
  # servers and a real mount: "A crypto-shred takes effect within the tenant key TTL
  # (I-K15)" and "A mounted client that is cut off drops the content at its limit (I-CC12,
  # I-CC6)".

  # --- Writable mmap (ADR-013, I-O8) ---

  # @unit scenario "Writable shared mmap returns ENOTSUP" → kiseki-client/src/fuse_fs.rs::writable_mmap_returns_enotsup
  #   + kiseki-audit/src/event.rs::writable_mmap_enotsup_value

  # --- Multi-endpoint client resilience (ADR-019, I-O9) ---

  # What an NFS client or an S3 client does when its server is gone is up to that client.
  # Kiseki's part is that every node serves the same: multi-node-raft.feature, "What is
  # made over NFS without a byte in it is on every node and outlasts a restart (I-V2)" and
  # "Read survives leader failure (D-1)".

  # Not built: no shipped client asks for the shards . A client asks any node, and the
  # node finds the shard.
  @library @deferred-feature
  Scenario: Native client discovery updates after shard split
    Given the native client has cached discovery results
    And shard "shard-1" splits into "shard-1" and "shard-1b"
    When the native client's discovery cache TTL expires
    Then it re-queries discovery from a seed endpoint
    And receives the updated shard list including "shard-1b"
    And routes subsequent operations to the correct shard

  # --- Node lifecycle / operator drain workflow (ADR-035, spec-only) ---

  @library
  Scenario: Operator workflow — graceful node retirement
    Given the cluster admin needs to retire node "n7" for hardware refresh
    And the cluster has 5 Active nodes [n1..n5] including n7
    When the operator runs `kiseki-admin node drain n7`
    Then the control plane validates that draining n7 leaves every shard with sufficient capacity for RF=3 (I-N4)
    And n7 transitions to Draining
    And progress is reported per shard (leadership transfers, learner adds, voter promotions)
    And on completion n7 transitions to Evicted
    And the operator is signalled completion with a per-shard summary
    And every state transition is recorded in the cluster audit shard (I-N6)

  @library
  Scenario: Operator workflow — drain refused, replacement added, drain re-issued
    Given the cluster has exactly 3 Active nodes [n1, n2, n3]
    When the operator runs `kiseki-admin node drain n1`
    Then the request is refused with "insufficient capacity to maintain RF=3" (I-N4)
    When the operator adds a replacement node n4
    And the operator re-runs `kiseki-admin node drain n1`
    Then the drain is accepted and proceeds per the standard protocol
    And the audit log records both the refusal and the successful drain

  @library
  Scenario: Operator workflow — drain cancellation
    Given node n1 is Draining with voter replacement in progress
    When the operator runs `kiseki-admin node drain-cancel n1`
    Then n1 transitions Draining → Active (I-N7)
    And the cancellation reason is recorded in the audit log
    And subsequent operations on n1 succeed normally

  # --- Dedup refcount access control (ADR-017) ---

  # @unit scenario "Dedup timing side channel" → kiseki-audit/src/event.rs::dedup_timing_normalization

  # --- Workflow Advisory operational signals (ADR-020) ---

  # @unit scenarios moved to crate-level unit tests:
  # "Advisory subsystem health" → kiseki-audit/src/event.rs::advisory_health_metrics_shape
  # "Advisory audit batching": see "How many hints of a workflow were taken is in its tenant's records" in workflow-advisory.feature

  # Not built: `data_path_blocked_on_advisory_total`, and any alert. That reads and writes
  # do not wait for a hint is in workflow-advisory.feature, "Advisory channel outage does
  # not affect data path".
  @library @deferred-feature
  Scenario: Advisory subsystem isolation verified operationally
    Given synthetic load drives the advisory subsystem to 100% of its runtime capacity
    When data-path operations continue in parallel
    Then data-path p50 / p99 / p999 latencies remain within their published SLOs (I-WA2)
    And the operational metric `data_path_blocked_on_advisory_total` remains 0
    And if the metric ever rises above 0, a P0 alert fires and the advisory subsystem is candidate for circuit-break

  # PARKED (audit-emission gap): the step asserting this claim wrote the
  # audit event itself and then asserted the log was non-empty, so it
  # passed whether or not any production path emits. No emitter exists:
  # `kiseki-keymanager` emits only `KeyRotation` and there is no
  # alerting subsystem in `crates/` at all. The claim is recorded in
  # `specs/escalations/audit-emission-gap.md` and the step now fails
  # loudly rather than fabricating. Restore the line when emission lands.
  # Not built: `advisory_health_status` and `data_path_health_status` exist nowhere in the
  # code.
  @library @deferred-feature
  Scenario: Advisory subsystem outage F-ADV-1 — operator-visible state
    Given the advisory subsystem on one node becomes unresponsive (F-ADV-1)
    When operational health checks run
    Then `advisory_health_status` for that node reports "unhealthy"
    And `data_path_health_status` for that node remains "healthy"
    And no tenant data-path operation records any failure attributable to this outage
