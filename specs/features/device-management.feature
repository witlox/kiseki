Feature: Device management and pool capacity (ADR-024)

  Device lifecycle, capacity thresholds, automatic evacuation,
  and EC repair. Storage admin manages devices via API.

  Background:
    Given a Kiseki cluster with 2 affinity pools:
      | pool      | device_class | durability | devices |
      | fast-nvme | NVMe-U.2     | EC 4+2     | 6       |
      | bulk-hdd  | HDD-Bulk     | EC 8+3     | 12      |
    And a cluster admin authenticated with admin certificate

  # === Device lifecycle ===

  # Removed 2026-12-29: their steps changed a list of labels in the test itself, and no server
  # was asked. A disk is added by configuration and a restart (ADR-050 rev 3). The others are
  # "A disk is emptied and taken out of a node that works on" and "A dead disk is given up when
  # its chunks are stored again" (chunk-storage.feature), on running servers, and the tests in
  # kiseki-server/src/devices/tests.rs, a cancelled evacuation included.

  # Device failure: "A dead disk is given up when its chunks are stored again"
  # (chunk-storage.feature) as well.

  # === Capacity thresholds (per device class) ===

  # Not built: nothing acts on these states (I-C5), and PoolStatus uses 70%
  # and 85% for every class of device.
  @library @deferred-feature
  Scenario: NVMe pool enters Warning state at 75%
    Given pool "fast-nvme" is at 74% capacity
    When a write brings it to 76%
    Then the pool health transitions to "Warning"
    And a telemetry event is emitted
    And writes continue to succeed

  # Not built, as above.
  @library @deferred-feature
  Scenario: NVMe pool enters Critical state at 85% — new placements rejected
    Given pool "fast-nvme" is at 84% capacity
    When a write brings it to 86%
    Then the pool health transitions to "Critical"
    And new chunk placements to "fast-nvme" are rejected
    And the placement engine redirects to a sibling NVMe pool if available

  # Not built, as above.
  @library @deferred-feature
  Scenario: HDD pool tolerates higher fill — Warning at 85%
    Given pool "bulk-hdd" is at 84% capacity
    Then the pool health is still "Healthy"
    When a write brings it to 86%
    Then the pool health transitions to "Warning"

  # A full pool: "Chunk pool full returns a clean 507, not a 500"
  # (multi-node-raft.feature), on a running server.

  # @unit scenarios moved to crate-level unit tests:
  #   - pool.rs: pool_redirection_stays_within_device_class, no_sibling_pool_returns_enospc
  #   - device.rs: device_state_transition_audit_event

  # === Automatic evacuation on health warnings ===

  # Not built: no node reads what a drive says of its own health (I-D3).
  @library @deferred-feature
  Scenario: SSD SMART wear triggers auto-evacuation
    Given device "dev-1" in pool "fast-nvme" reports SMART wear 92%
    Then the device is automatically marked "Evacuating"
    And background migration begins without admin intervention
    And an alert is emitted for the cluster admin

  # Not built, as above.
  @library @deferred-feature
  Scenario: HDD bad sectors trigger auto-evacuation
    Given device "dev-5" in pool "bulk-hdd" reports 150 reallocated sectors
    Then the device is automatically marked "Evacuating"
    And an alert is emitted

  # === Device state audit trail (I-D2) ===

  # === EC fragment placement (I-D4) ===

  # === System partition monitoring ===

  # Not built: no node looks at the RAID of its system partition.
  @library @deferred-feature
  Scenario: System partition RAID-1 degraded — warning
    Given the system partition is RAID-1 on 2 SSDs
    When one SSD fails
    Then Kiseki logs a WARNING about degraded system RAID
    And Kiseki continues operating normally
    And the cluster admin is alerted to replace the drive

  # Not built, as above.
  @library @deferred-feature
  Scenario: System partition both drives failed — refuse to start
    Given both system RAID-1 drives have failed
    When Kiseki attempts to start
    Then startup is aborted with CRITICAL error
    And the message indicates system partition is unavailable
