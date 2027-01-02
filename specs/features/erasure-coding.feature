Feature: Erasure coding — chunk durability across devices (ADR-005, ADR-024)

  Chunks split into data + parity fragments distributed across
  JBOD devices. Survives device failures up to parity count.

  Background:
    Given a pool "fast-nvme" with EC 4+2 on 6 NVMe devices
    And a pool "bulk-hdd" with EC 8+3 on 12 HDD devices

  # === Repair ===

  # Device failure (I-D1): "A dead disk is given up when its chunks are stored
  # again" (chunk-storage.feature), on running servers; the piece that is
  # computed again from parity:
  # crates/kiseki-chunk-cluster/src/scrub_adapters.rs.

  # Not built: a repair does not ask for a rate. rebalance_rate_mb_s bounds
  # what is moved off a device that is emptied ("A disk is emptied and taken
  # out of a node that works on", chunk-storage.feature, with writes
  # meanwhile).
  @library @deferred-feature
  Scenario: Repair during normal I/O
    Given a repair is in progress for device d3
    When new writes target pool "fast-nvme"
    Then new writes succeed (placed on healthy devices, skipping d3)
    And repair runs at bounded rate (rebalance_rate_mb_s)

  # === Placement (CRUSH-like, I-D4) ===

  # Not built: a new device takes new chunks, and none that are there already.
  @library @deferred-feature
  Scenario: Device addition triggers rebalance
    Given pool "fast-nvme" has 6 devices
    When device d7 is added
    Then some fragments are migrated to d7 (rebalance)
    And placement is recomputed for affected chunks
