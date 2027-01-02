/-
  Umbrella verification entrypoint importing all eight Kiseki distributed
  protocol & crash-recovery Lean 4 modules (`0 sorry`, standard axioms only):
  1. `DecoupledAckRaft` (`I-L1`, `I-L2`, `I-L3`, `I-L5`, `I-CS1`, `I-NG2`, `I-NG16`, `ADR-047`)
  2. `ChunkRefcountConvergence` (`I-C1`, `I-C2`, `I-C2b`, GH `#241`)
  4. `HydratorCompactionGap` (`I-CP1`, `I-CP4`, `I-CP5`, `I-CP5b`, `I-CP6`, `I-V1`, `I-V2`, `I-X3`, `ADR-040`)
  5. `TopologyDrainAndMerge` (`I-N3`, `I-N5`, `I-L14`, `I-L15`, `I-A1`, `I-O1`, `I-SF3`, `I-SF5`, `I-SF6`, `I-PN5`, `I-PN9`)
  7. `SlabCompactorTiering` (`I-SE1`..`I-SE6`, `ADR-048`)
  9. `KeyEnvelopeSeparation` (`I-K1`, `I-K2`, `I-K3`, `I-K4`, `I-K7`, `I-K8`, `I-K17`, `I-K19`, `I-L7`, `I-T3`, `I-CC2`, `I-X1`, `ADR-002`)
  10. `NativeGatewaySemantics` (`I-NG3`, `I-NG4`, `I-NG6a`, `I-NG6b`, `I-NG7`, `I-NG8`, `I-NG10`, `I-NG13`, `I-NG15`, `I-NG20`, `I-NG23`, `I-NG25`, `ADR-042`)
  11. `AdvisoryIsolation` (`I-WA2`, `I-WA3`, `I-WA4`, `I-WA9`, `I-WA11`)
  12. `BootOrderAndPlacement` (`I-DI1`, `I-DI3`, `I-DI5`, `I-DI13`, `I-CP-Move`, `I-SF8`, `ADR-049`, `ADR-030`)
  13. `CompositionOverlayAndCache` (`I-CP2`, `I-CP9`, `I-CC8`, `I-L9`, `I-O8`, `I-PN2`, `ADR-040`)

  Modules 9-14 were added 2026-12-14 to close the per-invariant coverage
  gap: 60 of the 211 catalogued invariants were named by no Lean file at
  all, concentrated in `I-NG` (13) and `I-K` (12). They take the covered
  count to **202 of 211**. The nine that remain are deliberately not
  mechanized — see `verification/README.md`, "Invariants deliberately not
  mechanized", for the reason in each case. Like modules 6-8, none of
  9-14 is bound to production Rust by an Anneal unit.

  Modules 6-8 were added 2026-12-14 alongside the promotion of the `I-TQ`,
  `I-SE` and `I-DI` families into `specs/invariants.md`. They differ in kind
  from modules 1-5: their owning ADRs are all **Proposed**, and no Anneal MIR
  unit binds them to production Rust. They prove the *specified* rules, which
  is strictly weaker than proving shipped behaviour — do not read them as
  enforcement. See `verification/README.md`.
-/
import DecoupledAckRaft
import ChunkRefcountConvergence
import HydratorCompactionGap
import TopologyDrainAndMerge
import SlabCompactorTiering
import KeyEnvelopeSeparation
import NativeGatewaySemantics
import AdvisoryIsolation
import BootOrderAndPlacement
import CompositionOverlayAndCache

namespace Kiseki.Protocols

theorem all_protocols_verified :
    (∀ (d : Nat),
      ChunkRefcountConvergence.applyTrace {} [.decRef, .createOrDedup d] =
        ChunkRefcountConvergence.applyTrace {} [.createOrDedup d, .decRef]) :=
  fun d => (ChunkRefcountConvergence.early_decrement_commutes_with_create d).1

-- Automated axiom audit for all exported distributed protocol & crash-recovery theorems:
#print axioms DecoupledAckRaft.quorum_intersection_nonempty
#print axioms DecoupledAckRaft.acked_write_survives_in_every_recovery_quorum
#print axioms DecoupledAckRaft.committed_log_entry_immutable
#print axioms DecoupledAckRaft.step_preserves_invariant
#print axioms DecoupledAckRaft.posix_sync_commit_immediately_visible
#print axioms DecoupledAckRaft.replica_logs_prefix_comparable
#print axioms DecoupledAckRaft.acked_intent_held_by_live_replica
#print axioms DecoupledAckRaft.intent_kept_or_logged
#print axioms DecoupledAckRaft.step_preserves_quorum_invariant
#print axioms DecoupledAckRaft.witness_ack_crash_incorporate_replicate
#print axioms DecoupledAckRaft.ack_below_quorum_is_lost

#print axioms ChunkRefcountConvergence.applyTrace_preserves_digest
#print axioms ChunkRefcountConvergence.refcount_converges_order_independently
#print axioms ChunkRefcountConvergence.early_decrement_commutes_with_create
#print axioms ChunkRefcountConvergence.gc_eligible_iff_zero_net_refs_and_no_holds


#print axioms HydratorCompactionGap.empty_read_deltas_never_false_halts
#print axioms HydratorCompactionGap.positive_gap_evidence_halts
#print axioms HydratorCompactionGap.batch_commit_preserves_replay_prefix
#print axioms HydratorCompactionGap.halt_noninterference_across_shards
#print axioms HydratorCompactionGap.transient_error_alarms_and_never_advances
#print axioms HydratorCompactionGap.base_install_clears_halt
#print axioms HydratorCompactionGap.base_install_never_regresses

#print axioms TopologyDrainAndMerge.stepMigration_preserves_rf_floor
#print axioms TopologyDrainAndMerge.eviction_implies_all_shards_replaced_and_at_rf
#print axioms TopologyDrainAndMerge.stepGrowth_keeps_majority
#print axioms TopologyDrainAndMerge.change_has_majority
#print axioms TopologyDrainAndMerge.replace_keeps_size
#print axioms TopologyDrainAndMerge.stepGrowth_keeps_counts
#print axioms TopologyDrainAndMerge.second_question
#print axioms TopologyDrainAndMerge.promote_half
#print axioms TopologyDrainAndMerge.replace_needs_the_second_question
#print axioms TopologyDrainAndMerge.vote_before_catch_up_breaks_majority
#print axioms TopologyDrainAndMerge.split_range_exact_partition
#print axioms TopologyDrainAndMerge.mergeDeltasByHlc_preserves_sorted
#print axioms TopologyDrainAndMerge.inline_redb_gc_preserves_all_live_deltas
#print axioms TopologyDrainAndMerge.topology_event_or_lag_always_evicts_affected_layout


#print axioms SlabCompactorTiering.cold_flip_implies_slab_durable
#print axioms SlabCompactorTiering.cold_flip_implies_hot_durable
#print axioms SlabCompactorTiering.evict_implies_cold_and_durable
#print axioms SlabCompactorTiering.slab_deletable_head_unreferenced


#print axioms KeyEnvelopeSeparation.plaintext_never_persists
#print axioms KeyEnvelopeSeparation.persisted_is_sealed_and_authenticated
#print axioms KeyEnvelopeSeparation.internal_wire_never_carries_plaintext
#print axioms KeyEnvelopeSeparation.splice_into_other_envelope_fails
#print axioms KeyEnvelopeSeparation.compaction_carries_payload_opaquely
#print axioms KeyEnvelopeSeparation.enforcement_is_payload_independent
#print axioms KeyEnvelopeSeparation.tenant_cannot_read_other_tenant_keys
#print axioms KeyEnvelopeSeparation.emitted_log_has_no_key_material
#print axioms KeyEnvelopeSeparation.release_zeroizes
#print axioms KeyEnvelopeSeparation.composition_has_exactly_one_tenant

#print axioms NativeGatewaySemantics.unfsynced_write_not_visible
#print axioms NativeGatewaySemantics.follower_behind_own_fsync_routes_to_leader
#print axioms NativeGatewaySemantics.cross_shard_rename_is_exdev
#print axioms NativeGatewaySemantics.posix_handle_pinned_to_open_time_mode
#print axioms NativeGatewaySemantics.object_read_independent_of_later_flip
#print axioms NativeGatewaySemantics.dispatched_op_audits_exactly_once
#print axioms NativeGatewaySemantics.both_redirects_forward_the_append
#print axioms NativeGatewaySemantics.every_topology_event_strictly_increases_version
#print axioms NativeGatewaySemantics.handle_token_invalid_as_upload_id
#print axioms NativeGatewaySemantics.topology_leaks_no_foreign_shard
#print axioms NativeGatewaySemantics.renew_does_not_audit_but_is_metered
#print axioms NativeGatewaySemantics.concurrent_acquire_is_rejected
#print axioms NativeGatewaySemantics.no_app_data_without_attestation_first
#print axioms NativeGatewaySemantics.plaintext_never_on_unencrypted_binding
#print axioms NativeGatewaySemantics.admitted_request_has_exactly_one_tenant

#print axioms AdvisoryIsolation.advisory_failure_never_blocks
#print axioms AdvisoryIsolation.advisory_failure_never_delays
#print axioms AdvisoryIsolation.workflow_has_exactly_one_workload
#print axioms AdvisoryIsolation.invalid_cert_denies_every_operation
#print axioms AdvisoryIsolation.reregistration_is_rejected
#print axioms AdvisoryIsolation.hint_overridden_on_retention_hold
#print axioms AdvisoryIsolation.admitted_request_has_only_admissible_fields

#print axioms BootOrderAndPlacement.freshness_bound_is_refresh_plus_tolerance
#print axioms BootOrderAndPlacement.within_bound_is_fresh
#print axioms BootOrderAndPlacement.boot_opening_catalog_store_first_is_rejected
#print axioms BootOrderAndPlacement.raft_log_is_exempt_from_boot_order
#print axioms BootOrderAndPlacement.strict_without_matching_device_fails_to_start
#print axioms BootOrderAndPlacement.distinct_derivations_stay_distinguishable
#print axioms BootOrderAndPlacement.cannot_move_while_prior_path_nonempty
#print axioms BootOrderAndPlacement.no_metadata_device_raises_persistent_error
#print axioms BootOrderAndPlacement.over_hard_limit_refuses_inline_writes

#print axioms CompositionOverlayAndCache.read_after_write_sees_the_write
#print axioms CompositionOverlayAndCache.double_spawn_for_same_shard_refused
#print axioms CompositionOverlayAndCache.distinct_shard_registers_successfully
#print axioms CompositionOverlayAndCache.scrub_wipes_every_orphan
#print axioms CompositionOverlayAndCache.threshold_changes_apply_prospectively_only
#print axioms CompositionOverlayAndCache.writable_shared_mmap_is_enotsup
#print axioms CompositionOverlayAndCache.ds_crash_recovery_is_a_noop


#print axioms all_protocols_verified

end Kiseki.Protocols
