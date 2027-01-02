Feature: Native Client — Client-side library with FUSE, encryption, and transport selection
  The Native Client runs in workload processes on compute nodes. Exposes
  POSIX (FUSE) and native API. Performs tenant-layer encryption — plaintext
  never leaves the workload process. Discovers shards/views/gateways
  dynamically from the data fabric without control plane access.

  Background:
    Given a compute node on the Slingshot fabric
    And tenant "org-pharma" with an active workload "training-run-42"
    And tenant KEK "pharma-kek-001" available via tenant KMS
    And native client library linked into the workload process

  # --- Bootstrap and discovery ---

  # Not built: a client does not look for shards, views and gateways. It is given the
  # addresses of nodes (--endpoint, --seeds), and needs nothing but those.
  @library @deferred-feature
  Scenario: Client bootstraps without control plane access
    Given the compute node is on the SAN fabric only (no control plane network)
    When the native client initializes
    Then it discovers available shards, views, and gateways via the data fabric
    And it authenticates with tenant credentials
    And it obtains tenant KEK material from the tenant KMS
    And it is ready to serve reads and writes
    And no direct control plane connectivity was required

  # Not built: the client has one transport, TCP. `TransportSelector` in kiseki-client is
  # asked by nothing.
  @library @deferred-feature
  Scenario: Client selects best available transport
    Given the compute node has:
      | transport    | available |
      | libfabric/CXI| yes       |
      | RDMA verbs   | no        |
      | TCP          | yes       |
    When the native client initializes
    Then it selects libfabric/CXI as the primary transport (highest performance)
    And falls back to TCP if CXI connection fails
    And the transport selection is transparent to the workload

  # --- Native API read path ---

  # @unit scenarios moved to crate-level unit tests:
  # "Native API direct read" → kiseki-client/src/fuse_fs.rs::native_api_direct_read_same_path_as_fuse

  # --- Write path ---

  # --- RDMA path ---

  # Not built: as above. Sealed content comes over the sealed link (I-NG25,
  # native-gateway.feature), over TCP.
  @library @deferred-feature
  Scenario: One-sided RDMA read for pre-encrypted chunks
    Given the transport is libfabric/CXI with one-sided RDMA capability
    And chunk "c50" is stored as system-encrypted ciphertext on a storage node
    When the native client issues a one-sided RDMA read for "c50"
    Then the ciphertext is transferred directly to client memory (no target CPU)
    And the client decrypts in-process using tenant KEK → system DEK
    And the storage node CPU is not involved in the transfer
    And wire encryption is provided by the pre-encrypted nature of the chunk

  # --- Failure paths ---

  # @unit scenario "Native client process crashes" → kiseki-client/src/fuse_fs.rs::crash_semantics_committed_survives

  # A client reads through a node, and that node asks the others: "Read survives leader
  # failure (D-1)" (multi-node-raft.feature), and "6-node EC read fails when 3 fragments
  # are unrecoverable" (chunk-storage.feature).

  # Not built: as above.
  @library @deferred-feature
  Scenario: Transport failover — CXI to TCP
    Given the native client is using libfabric/CXI
    When the CXI transport fails (NIC issue, fabric partition)
    Then the client falls back to TCP transport
    And operations continue at reduced performance
    And the client periodically attempts to reconnect via CXI
    And the failover is transparent to the workload

  # --- Discovery protocol (ADR-008) ---

  # Not built: a mount that reaches none of its seeds ends with an error. It does not try
  # again by itself.
  @library @deferred-feature
  Scenario: All seed endpoints unreachable — discovery fails
    Given the native client is configured with seed list [node1:9100, node2:9100]
    And both seed endpoints are unreachable
    When the native client attempts to initialize
    Then discovery fails with retriable "no seeds reachable" error
    And the client retries with exponential backoff
    And the workload receives EIO until discovery succeeds

  # Not built: as above, there is no discovery.
  @library @deferred-feature
  Scenario: Discovery returns shard and view topology
    Given the native client connects to seed endpoint node1:9100
    When it sends a discovery request
    Then the response contains:
      | field              | example                                    |
      | shards             | [{shard_id, leader_node, key_range}, ...]   |
      | views              | [{view_id, protocol, endpoint}, ...]        |
      | gateways           | [{protocol, transport, endpoint}, ...]      |
      | auth_requirements  | mTLS required, IdP optional                 |
    And the client caches the discovery response with TTL
    And no tenant-sensitive information is in the discovery response

  # --- Edge cases ---

  # GCP transport-profile run 2026-05-04 (3rd attempt): the chunk-store
  # multi-extent path (commit 973d331) panicked with "index out of bounds"
  # when called with empty data. A FUSE `create` on a brand-new file
  # passes Vec::new() down through gateway.write → chunks.write_chunk;
  # the new alloc-loop returned an empty extents Vec and the next line
  # indexed [0]. Documents the contract: empty files are valid and must
  # round-trip without panic.
  @library
  Scenario: FUSE create on empty file round-trips (Bug 5 regression guard)
    Given the native client mounts namespace "default" at /mnt/kiseki
    When the workload creates an empty file "touch-target" via FUSE
    Then the create returns success and reading the file returns zero bytes

  # Two clients that write into one file: kiseki-client/tests/fuse_shred.rs
  # (two_mounts_write_one_file) and kiseki-gateway/tests/posix_verbs.rs
  # (ranges_written_through_two_servers_are_all_there).

  # @unit scenario "FUSE mount with read-only namespace" → kiseki-client/src/fuse_fs.rs::read_only_namespace_rejects_writes

  # --- Workflow Advisory integration (ADR-020) ---
  # @unit scenarios moved to crate-level unit tests:
  # "Client declares a workflow" → kiseki-client/src/advisory.rs::declare_workflow_returns_session_with_correlation
  # "Pattern-detector origin" → kiseki-client/src/advisory.rs::pattern_detector_emits_sequential_hint
  # "Client declares prefetch ranges" → kiseki-client/src/advisory.rs::prefetch_ranges_batched
  # "Client throttles on backpressure" → kiseki-client/src/advisory.rs::hard_backpressure_telemetry_has_retry_after
  # "Advisory disabled" → kiseki-client/src/advisory.rs::advisory_disabled_degrades_gracefully

  # =====================================================================
  # Client-side cache (ADR-031)
  # =====================================================================

  # @unit scenarios moved to crate-level unit tests:
  # "Pinned mode stages a dataset", "Staging handoff", "Staging beyond capacity"
  #   → multi-node-raft.feature, "A dataset is fetched before a job…", and
  #   kiseki-client/src/disk_cache/tests/staging.rs

  # What a client may keep: multi-node-raft.feature, "A client is told what it may keep" (I-CC9)

  # @unit scenario "Per-node cache capacity enforcement" → kiseki-client/src/pool/tests.rs::all_pools_take_four_fifths_of_the_disk_and_none_writes_when_it_is_full
