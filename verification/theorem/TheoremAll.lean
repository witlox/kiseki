/-
  Umbrella for the mechanized theorem (`specs/theorem.md`). `verify.sh`
  audits every `#print axioms` line below against {propext, Quot.sound} and
  replays the same declarations through nanoda_bin; the count is pinned to the
  `Kiseki.Theorem.*` entries of `REPLAY_DECLS`.
-/
import TheoremWitness
import TheoremRefLemmas
import TheoremBridge
import TheoremMain
import BridgeKeyEnvelopeSeparation
import BridgeAdvisoryIsolation
import BridgeDecoupledAckRaft
import BridgeChunkRefcountConvergence
import BridgeBootOrderAndPlacement
import BridgeHydratorCompactionGap
import BridgeCompositionOverlayAndCache
import BridgeTopologyDrainAndMerge
import BridgeSlabCompactorTiering
import BridgeNativeGatewaySemantics
import BridgeViewPinKernel
import BridgeAuditPolicyKernel
import BridgeLogShardKernel
import BridgeTenantPolicyKernel
import BridgeClientCacheKernel
import BridgeKeyEpochDedupKernel
import BridgeCrushPlacementKernel
import BridgeReclaimFenceKernel
import BridgeShardRangeKernel
import BridgeRightsKernel
import BridgeAuditRetentionKernel
import BridgeNodeDrainKernel

#print axioms Kiseki.Theorem.reference_satisfies
#print axioms Kiseki.Theorem.witness
#print axioms Kiseki.Theorem.Cfg.quorum_const
#print axioms Kiseki.Theorem.F2_const
#print axioms Kiseki.Theorem.safety_from_lemmas
#print axioms Kiseki.Theorem.reference_lemmas

-- Phase 23c: (N), the π_adm line, and the theorem as one statement.
#print axioms Kiseki.Theorem.kiseki_safety
#print axioms Kiseki.Theorem.reference_satisfies_all
#print axioms Kiseki.Theorem.n_from_lemmas
#print axioms Kiseki.Theorem.ref_NLemmas
#print axioms Kiseki.Theorem.n_witness
#print axioms Kiseki.Theorem.names_item_is_needed
#print axioms Kiseki.Theorem.rev1_breaks_N
#print axioms Kiseki.Theorem.rev1_other_lemmas

-- (Z), the rights inside a tenant.
#print axioms Kiseki.Theorem.clause_Z
#print axioms Kiseki.Theorem.policy_narrows
#print axioms Kiseki.Theorem.admin_only_rights
#print axioms Kiseki.Theorem.closed_directory
#print axioms Kiseki.Theorem.unidentified_least
#print axioms Kiseki.Theorem.unknown_groups_least
#print axioms Kiseki.Theorem.ref_ZLemmas
#print axioms Kiseki.Theorem.z_witness
#print axioms Kiseki.Theorem.everybody_breaks_Z
#print axioms Kiseki.Theorem.open_other_lemmas

-- Phase 23b bridges (rule 6): each proves an abstract lemma from a
-- protocol module's own theorems.
#print axioms Kiseki.Theorem.policy_falsifies_no_clause
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L3
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L5
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_CS1_ack
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_V2_watermark
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L1
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L2
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.witness_meets_bridge_hypotheses
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.quorum_meets_each_set
#print axioms Kiseki.Theorem.BridgeDecoupledAckRaft.swap_is_seen
#print axioms Kiseki.Theorem.BridgeChunkRefcountConvergence.bridge_I_C2
#print axioms Kiseki.Theorem.BridgeChunkRefcountConvergence.coupled_admits_deletion
#print axioms Kiseki.Theorem.BridgeBootOrderAndPlacement.cp_move_supports_I_X3
#print axioms Kiseki.Theorem.BridgeBootOrderAndPlacement.move_without_guard_falsifies_I_X3
#print axioms Kiseki.Theorem.BridgeBootOrderAndPlacement.ordinary_restart_meets_hypotheses
#print axioms Kiseki.Theorem.BridgeHydratorCompactionGap.hydrator_store_I_X3
#print axioms Kiseki.Theorem.BridgeHydratorCompactionGap.hydrator_views_I_V2
#print axioms Kiseki.Theorem.BridgeHydratorCompactionGap.advance_without_apply_breaks_refinement
#print axioms Kiseki.Theorem.BridgeHydratorCompactionGap.witness_commits
#print axioms Kiseki.Theorem.BridgeCompositionOverlayAndCache.overlay_store_I_V2
#print axioms Kiseki.Theorem.BridgeCompositionOverlayAndCache.redb_first_read_breaks_refinement
#print axioms Kiseki.Theorem.BridgeCompositionOverlayAndCache.inline_threshold_I_L3
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.drain_I_N3_quorum
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.drain_witness
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.real_drain_valid
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.growth_I_L15_quorum
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.growth_I_A1_quorum
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.growth_witness
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.hollow_growth_breaks_I_L15
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.old_set_counts_for_I_L15
#print axioms Kiseki.Theorem.BridgeTopologyDrainAndMerge.three_of_five_and_of_four
#print axioms Kiseki.Theorem.BridgeSlabCompactorTiering.bridge_I_C2
#print axioms Kiseki.Theorem.BridgeSlabCompactorTiering.bridge_I_V4
#print axioms Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_V5
#print axioms Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_A7_policy
#print axioms Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_NG7
#print axioms Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_NG23
#print axioms Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V4
#print axioms Kiseki.Theorem.BridgeViewPinKernel.bridge_I_CS2
#print axioms Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V3
#print axioms Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V5
#print axioms Kiseki.Theorem.BridgeAuditPolicyKernel.bridge_I_A1_append_only
#print axioms Kiseki.Theorem.BridgeAuditPolicyKernel.bridge_I_A2
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L4_retention
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L4_members
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_V2
#print axioms Kiseki.Theorem.BridgeLogShardKernel.witness_members_admit
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_V1_members
#print axioms Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_K9
#print axioms Kiseki.Theorem.BridgeReclaimFenceKernel.bridge_I_C2
#print axioms Kiseki.Theorem.BridgeReclaimFenceKernel.bridge_I_C2b_sweep
#print axioms Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_T1
#print axioms Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_K15
#print axioms Kiseki.Theorem.BridgeClientCacheKernel.bridge_I_CC12
#print axioms Kiseki.Theorem.BridgeKeyEpochDedupKernel.bridge_I_K10
#print axioms Kiseki.Theorem.BridgeKeyEpochDedupKernel.bridge_I_K6
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_CS1_kernel
#print axioms Kiseki.Theorem.BridgeCrushPlacementKernel.bridge_I_L5
#print axioms Kiseki.Theorem.BridgeReclaimFenceKernel.bridge_I_C2b
#print axioms Kiseki.Theorem.BridgeReclaimFenceKernel.fence_refuses_under_hold
#print axioms Kiseki.Theorem.BridgeShardRangeKernel.bridge_I_L14
#print axioms Kiseki.Theorem.BridgeShardRangeKernel.bridge_I_L17
#print axioms Kiseki.Theorem.BridgeShardRangeKernel.split_halves_partition
#print axioms Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc2
#print axioms Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc3
#print axioms Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc4
#print axioms Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc5
#print axioms Kiseki.Theorem.BridgeRightsKernel.policy_says_what_it_says
#print axioms Kiseki.Theorem.BridgeRightsKernel.policy_least
#print axioms Kiseki.Theorem.BridgeRightsKernel.rights_kernel_least
#print axioms Kiseki.Theorem.BridgeAuditRetentionKernel.bridge_I_A8
#print axioms Kiseki.Theorem.BridgeAuditRetentionKernel.nothing_leaves_under_a_hold
#print axioms Kiseki.Theorem.BridgeNodeDrainKernel.floor_holds
#print axioms Kiseki.Theorem.BridgeNodeDrainKernel.bridge_I_N3
#print axioms Kiseki.Theorem.BridgeNodeDrainKernel.real_drain_by_floor
#print axioms Kiseki.Theorem.BridgeNodeDrainKernel.least_const
#print axioms Kiseki.Theorem.BridgeNodeDrainKernel.floor_refuses_below_rf
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_X3
#print axioms Kiseki.Theorem.BridgeLogShardKernel.quorumOf_const
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L3
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L16
#print axioms Kiseki.Theorem.BridgeLogShardKernel.witness_incorporation
#print axioms Kiseki.Theorem.BridgeLogShardKernel.bridge_I_C2_kernel

-- Phase 23c bridges: the two modules Phase 23b left waiting for (N).
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_K1
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_L7
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_K2
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_K4
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_T3
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.witness
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.plaintext_image_not_confined
#print axioms Kiseki.Theorem.BridgeKeyEnvelopeSeparation.unfiltered_log_not_wrapped
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.bridge_WA5
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.bridge_K4
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.bridge_K10
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.wa5_witness
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.payload_kept_out_by_admission
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.module_P_iff_one_aux
#print axioms Kiseki.Theorem.BridgeAdvisoryIsolation.hypotheses_bite
