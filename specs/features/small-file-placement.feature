Feature: Dynamic small-file placement and metadata capacity (ADR-030)

  System disk auto-detection, per-shard inline thresholds, metadata
  capacity management, workload-driven shard placement, and SSD
  read accelerators. The inline threshold determines whether a file's
  encrypted content is stored in small/objects (fjall, ADR-022 rev-5) (metadata tier) or
  as a chunk extent on a raw block device (data tier).

  Background:
    Given a Kiseki cluster with 3 nodes:
      | node   | root_disk   | root_size | media_type | data_devices    |
      | node-1 | /dev/nvme0  | 256 GB    | Nvme       | 4x 20TB HDD    |
      | node-2 | /dev/nvme0  | 256 GB    | Nvme       | 4x 20TB HDD    |
      | node-3 | /dev/sda    | 256 GB    | Ssd        | 8x 15TB SSD    |
    And the default metadata limits are:
      | parameter              | value |
      | soft_limit_pct         | 50    |
      | hard_limit_pct         | 75    |
      | inline_floor_bytes     | 128   |
      | inline_ceiling_bytes   | 65536 |
      | raft_inline_mbps       | 10    |

  # === Two-tier redb layout ===

  # === Small-file data path (I-SF5) ===

  @library
  Scenario: File below threshold stored inline via Raft
    Given shard "shard-1" has inline threshold = 4096 bytes
    When a client writes a 512-byte file
    Then the gateway encrypts the file with envelope encryption
    And the encrypted payload is included in the Raft log entry as delta payload
    And the log entry is replicated to all voters
    And on apply the state machine offloads the payload to small/objects (fjall, ADR-022 rev-5)
    And the in-memory state machine retains only the delta header

  @library
  Scenario: File above threshold stored as chunk extent
    Given shard "shard-1" has inline threshold = 4096 bytes
    When a client writes a 100 KB file
    Then the gateway encrypts the file
    And a chunk extent is allocated on a raw block device
    And the encrypted data is written via O_DIRECT
    And the delta contains only the chunk_ref (no payload)
    And the Raft log entry carries metadata only

  # "Read path is transparent" is persistence.feature, "An acknowledged S3 object survives
  # a clean server restart", which reads one object of each kind; that each is where it
  # belongs is multi-node-raft.feature, "Small objects are kept in the log if the system
  # disks have room (I-SF1)".

  @library
  Scenario: Snapshot includes inline content (I-SF5)
    Given shard "shard-1" has 1000 inline files in small/objects (fjall, ADR-022 rev-5)
    When the state machine builds a snapshot
    Then the snapshot includes all 1000 inline file contents read from redb
    When a new learner receives this snapshot
    And installs it via install_snapshot
    Then the learner's small/objects (fjall, ADR-022 rev-5) contains all 1000 files
    And reads for those files succeed on the learner

  # === Metadata capacity management (I-SF2) ===

  @library
  Scenario: Emergency signal uses gRPC, not Raft
    Given node-2's disk is at 76% (above hard limit)
    And node-2 cannot write new Raft log entries (disk full for journal)
    When node-2 sends capacity report via data-path gRPC channel
    Then the shard leader receives the report
    And commits threshold reduction using votes from node-1 and node-3
    And node-2 receives the committed change via Raft replication

  # === GC for small/objects (fjall, ADR-022 rev-5) (I-SF6) ===

  @library
  Scenario: Inline file deletion cleans small/objects (fjall, ADR-022 rev-5)
    Given an inline file with chunk_id "abc123" exists in small/objects (fjall, ADR-022 rev-5)
    When the file is deleted (tombstone delta committed via Raft)
    And all consumer watermarks advance past the tombstone
    And truncate_log or compact_shard runs
    Then the entry for "abc123" is removed from small/objects (fjall, ADR-022 rev-5)
    And no orphan entry remains

  @library
  Scenario: Orphan detection in small/objects (fjall, ADR-022 rev-5)
    Given small/objects (fjall, ADR-022 rev-5) has 10,000 entries
    And the delta log references only 9,990 of them
    When a scrub or consistency check runs
    Then 10 orphan entries are detected
    And an alert is emitted for investigation

  # === #129 — multi-node inline correctness ===

  @integration @deferred-feature
  Scenario: Inline small file PUT on node 1 is GET-able on node 3
    Given a 3-node kiseki cluster
    And every node has its SmallObjectStore mounted
    When a 1 KB inline-eligible object is PUT through the gateway on node 1
    Then the AppendChunkAndDeltaRequest carries the ciphertext in inline_payloads
    And the Raft state-machine apply on every replica writes the ciphertext to its local SmallObjectStore keyed by chunk_id
    When the same object is GET through the gateway on node 3
    Then the gateway resolves the bytes from node 3's local SmallObjectStore
    And the returned bytes are identical to the PUT bytes
    And no chunk-fabric round-trip is made for the read

  # === Workload-driven shard placement ===

  # That a shard moves to fast disks, one vote at a time and while clients write, is
  # multi-node-raft.feature, "Votes leave slow disks by themselves while clients write
  # (I-SF4, I-SF3, I-A7)". A node that does not answer gets no vote, and the voters stay:
  # `a_voter_that_takes_no_part_holds_up_every_step` in
  # kiseki-server/src/by_itself/moves.rs. A move because of a shard's load is not built
  # (ADR-030, "Not built").

  # Not built: no alert of any kind.
  @library @deferred-feature
  Scenario: Homogeneous cluster — only threshold and split available
    Given all 3 nodes have identical hardware (NVMe root + HDD data)
    When shard "shard-1" metadata pressure exceeds soft limit
    Then the control plane lowers the inline threshold
    When the threshold is already at floor
    And shard exceeds the I-L6 split ceiling
    Then the shard is split
    When the shard does not exceed split ceiling
    Then an alert is emitted: "metadata tier at capacity, no placement options"

  # === SSD learners as read accelerators ===

  # Not built (ADR-030, "Not built"): learners as read accelerators. Every node is a
  # learner of every shard.
  @library @deferred-feature
  Scenario: Add SSD learner for read-heavy shard
    Given shard "shard-1" has RF=3 voters on HDD nodes
    And shard "shard-1" has high read IOPS for small files
    When an SSD learner is added to shard "shard-1"
    Then the learner receives the full Raft log
    And its small/objects (fjall, ADR-022 rev-5) is populated via log replay
    And read requests can be served from the SSD learner
    And the learner does NOT participate in elections
    And the learner does NOT count toward commit quorum

  # Not built: a vote moves because of the disks, never because of the load (ADR-030, "Not
  # built").
  @library @deferred-feature
  Scenario: Learner promoted to voter when workload persists
    Given shard "shard-1" has an SSD learner serving reads for 24 hours
    And the small-file workload persists
    When the control plane promotes the SSD learner to voter
    And demotes an HDD voter
    Then the shard has an SSD voter and improved write latency
    And the old HDD voter's data is eventually GC'd
