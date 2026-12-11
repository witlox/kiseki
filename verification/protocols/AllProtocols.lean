/-
  Umbrella verification entrypoint importing all five Kiseki distributed
  protocol & crash-recovery Lean 4 modules (`0 sorry`, standard axioms only):
  1. `DecoupledAckRaft` (`I-L1`, `I-L2`, `I-L3`, `I-L5`, `I-CS1`, `I-NG2`, `I-NG16`, `ADR-047`)
  2. `ChunkRefcountConvergence` (`I-C1`, `I-C2`, `I-C2b`, GH `#241`)
  3. `BlockJournalCrash` (`I-C8`, `ADR-029`)
  4. `HydratorCompactionGap` (`I-CP1`, `I-CP4`, `I-CP5`, `I-CP5b`, `I-CP6`, `I-V1`, `I-V2`, `I-X3`, `ADR-040`)
  5. `TopologyDrainAndMerge` (`I-N3`, `I-N5`, `I-L14`, `I-L15`, `I-O1`, `I-SF3`, `I-SF5`, `I-SF6`, `I-PN5`, `I-PN9`)
-/
import DecoupledAckRaft
import ChunkRefcountConvergence
import BlockJournalCrash
import HydratorCompactionGap
import TopologyDrainAndMerge

namespace Kiseki.Protocols

theorem all_protocols_verified :
    (∀ (d : Nat),
      ChunkRefcountConvergence.applyTrace {} [.decRef, .createOrDedup d] =
        ChunkRefcountConvergence.applyTrace {} [.createOrDedup d, .decRef]) ∧
    (∀ (bm0 : Nat → Bool) (batch : List BlockJournalCrash.JournalOp) (k : Nat) (mem : Nat → Bool),
      (BlockJournalCrash.recoverFromJournal (BlockJournalCrash.crashMidApply bm0 batch k mem)).diskBitmap =
        BlockJournalCrash.applyBatchToBitmap bm0 batch) :=
  ⟨fun d => (ChunkRefcountConvergence.early_decrement_commutes_with_create d).1,
   fun bm0 batch k mem => (BlockJournalCrash.crash_mid_apply_recovery_exact bm0 batch k mem).1⟩

-- Automated axiom audit for all exported distributed protocol & crash-recovery theorems:
#print axioms DecoupledAckRaft.quorum_intersection_nonempty
#print axioms DecoupledAckRaft.acked_write_survives_in_every_recovery_quorum
#print axioms DecoupledAckRaft.committed_log_entry_immutable
#print axioms DecoupledAckRaft.step_preserves_invariant
#print axioms DecoupledAckRaft.posix_sync_commit_immediately_visible

#print axioms ChunkRefcountConvergence.applyTrace_preserves_digest
#print axioms ChunkRefcountConvergence.refcount_converges_order_independently
#print axioms ChunkRefcountConvergence.early_decrement_commutes_with_create
#print axioms ChunkRefcountConvergence.gc_eligible_iff_zero_net_refs_and_no_holds

#print axioms BlockJournalCrash.applyOp_idempotent
#print axioms BlockJournalCrash.crash_mid_apply_recovery_exact
#print axioms BlockJournalCrash.replay_batch_idempotent

#print axioms HydratorCompactionGap.empty_read_deltas_never_false_halts
#print axioms HydratorCompactionGap.positive_gap_evidence_halts
#print axioms HydratorCompactionGap.batch_commit_preserves_replay_prefix
#print axioms HydratorCompactionGap.halt_noninterference_across_shards
#print axioms HydratorCompactionGap.transient_retry_bounded_and_promotes

#print axioms TopologyDrainAndMerge.stepMigration_preserves_rf_floor
#print axioms TopologyDrainAndMerge.eviction_implies_all_shards_replaced_and_at_rf
#print axioms TopologyDrainAndMerge.split_range_exact_partition
#print axioms TopologyDrainAndMerge.mergeDeltasByHlc_preserves_sorted
#print axioms TopologyDrainAndMerge.inline_redb_gc_preserves_all_live_deltas
#print axioms TopologyDrainAndMerge.topology_event_or_lag_always_evicts_affected_layout

#print axioms all_protocols_verified

end Kiseki.Protocols
