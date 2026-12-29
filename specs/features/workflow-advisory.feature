Feature: Workflow Advisory & Client Telemetry — bidirectional steering for HPC/AI workflows
  Clients declare a workflow, advance through phases, and send advisory hints to
  help storage steer placement, prefetch, caching, and QoS. Storage emits
  caller-scoped telemetry feedback (backpressure, locality, materialization lag,
  prefetch effectiveness, QoS headroom) on the same channel. Hints are advisory
  only: correctness, ACL, and quota decisions never depend on them. Telemetry
  never leaks cross-tenant information. The advisory subsystem is isolated from
  the data path.

  # 41 @unit scenarios moved to crate-level unit tests:
  # - kiseki-advisory/tests/workflow_advisory_unit.rs (48 tests)
  # - kiseki-advisory/src/policy.rs, telemetry.rs, workflow.rs, stream.rs, lookup.rs

  Background:
    Given a Kiseki cluster with Workflow Advisory enabled cluster-wide
    And organization "org-pharma" with project "clinical-trials" and workload "training-run-42"
    And a native client process pinned as client_id "cli-7f3a" under "training-run-42"
    And the workload's hint budget is:
      | field                      | value |
      | hints_per_sec              | 200   |
      | concurrent_workflows       | 4     |
      | phases_per_workflow        | 64    |
      | telemetry_subscribers      | 4     |
      | declared_prefetch_bytes    | 64GB  |
    And the workload's allowed profiles are [ai-training, ai-inference, hpc-checkpoint]
    And workflow_declares_per_sec is 10 and max_prefetch_tuples_per_hint is 4096

  # I-WA8 (route (a)): a lifecycle occurrence is recorded in the audit
  # log before it takes effect, on the caller's tenant shard. Against the
  # real server binary, so the runtime must hand the advisory service its
  # audit log; a node that never does refuses every declare.
  @integration @lemma:I-WA8
  Scenario: A workflow declared over advisory gRPC is in the server's audit log
    Given a running kiseki-server whose admin API needs no token
    And a workflow "audited-run-1" declared via advisory gRPC
    Then the server's audit log records that workflow's declaration (I-WA8)

  # ADR-021 §12. Another tenant's workflow is told as none, and telemetry says
  # what a tenant itself holds of the memory for unstored files.
  # Mutants: verification/mutants/I-WA5.patch, I-WA5-*.patch.
  @integration @lemma:I-WA5
  Scenario: A tenant is told what it uses itself, and nothing about others (I-WA5, I-WA6)
    Given a storage node with TLS that holds at most 8 MiB of unstored files
    And two tenants that each have a workflow and get telemetry about it
    When the first of them has written 3 MiB and more that are not stored yet
    Then the first of them is told to slow down
    And the second is told the same as before
    And what the second is told of the first one's workflow is what it is told of none
    And the node stops within 5 seconds although both still listen

  # I-WA8's other half: hints are too many for a record each, so a node writes one a second for
  # each workflow and what became of them, with their number.
  @integration @multi-node @lemma:I-WA8
  Scenario: How many hints of a workflow were taken is in its tenant's records (I-WA8)
    Given a 3-node mTLS kiseki cluster
    And two tenants that each have a workflow and get telemetry about it
    When each of them sends more hints in a second than it may
    Then the records of each say how many of its own hints were accepted and throttled

  @library
  Scenario: Advisory channel outage does not affect data path
    Given the advisory subsystem on the client's serving node becomes unresponsive
    When the client issues reads and writes for "checkpoint.pt"
    Then all operations complete with normal latency and durability
    And no data-path operation is delayed, blocked, or reordered by the advisory outage
    And the client observes that hint submissions time out or return "advisory_unavailable"
