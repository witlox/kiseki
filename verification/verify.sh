#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

PROTOCOLS_ONLY=0
if [[ "${1:-}" == "--protocols-only" ]]; then
  PROTOCOLS_ONLY=1
  shift
fi

# Expected number of in-place Anneal MIR units. Pinned to an exact count for
# the same reason the protocol theorem audit is: step 3 previously rejected
# only an EMPTY unit list, so deleting 23 of 24 units would still have printed
# "All 1/1 Anneal Receipt v3 files verified" and exited 0. A floor or a
# self-derived count cannot detect its own erosion.
EXPECTED_UNITS=28

# ---------------------------------------------------------------------------
# 1. Zero-Duplication Gate: zero standalone/copied .rs files in verification/
# ---------------------------------------------------------------------------
RS_COUNT="$(find "${SCRIPT_DIR}" -type f -name '*.rs' | wc -l | tr -d ' ')"
if [[ "${RS_COUNT}" != "0" ]]; then
  echo "error: zero-duplication invariant violated — found ${RS_COUNT} .rs file(s) under ${SCRIPT_DIR}:" >&2
  find "${SCRIPT_DIR}" -type f -name '*.rs' >&2
  exit 1
fi
echo "[1/5] Zero-duplication check passed (0 .rs files in verification/)."

# ---------------------------------------------------------------------------
# 2. In-Place Rust MIR Verification via Anneal (27 live production units)
# ---------------------------------------------------------------------------
if [[ "${PROTOCOLS_ONLY}" == "0" ]]; then
  if [[ -n "${CARGO_ANNEAL:-}" ]]; then
    ANNEAL_BIN="${CARGO_ANNEAL}"
  elif command -v cargo-anneal >/dev/null 2>&1; then
    ANNEAL_BIN="cargo-anneal"
  else
    echo "error: cargo-anneal not found in PATH (or CARGO_ANNEAL env var)." >&2
    echo "Install via: cargo install --locked cargo-anneal@0.2.0-alpha.17 && cargo anneal setup" >&2
    exit 2
  fi

  mkdir -p "${SCRIPT_DIR}/receipts"

  echo "[2/5] Running Anneal in-place MIR batch verification (batch.json)..."
  "${ANNEAL_BIN}" anneal verify \
    --batch "${SCRIPT_DIR}/batch.json" \
    --batch-jobs "${ANNEAL_BATCH_JOBS:-4}" \
    "$@"

  # -------------------------------------------------------------------------
  # 3. Cryptographic Receipt v3 Audit (28/28 verified & untainted)
  # -------------------------------------------------------------------------
  echo "[3/5] Auditing Receipt v3 artifacts for zero taint..."
  python3 - "${SCRIPT_DIR}/batch.json" "${SCRIPT_DIR}/receipts" "${EXPECTED_UNITS}" "${SCRIPT_DIR}/.." <<'PY'
import hashlib
import json
import pathlib
import sys

batch_path = pathlib.Path(sys.argv[1])
receipts_dir = pathlib.Path(sys.argv[2])
expected_units = int(sys.argv[3])
repo_root = pathlib.Path(sys.argv[4]).resolve()
batch = json.loads(batch_path.read_text())
units = batch.get("units", [])
if not units:
    raise SystemExit("error: batch.json contains zero units")
if len(units) != expected_units:
    raise SystemExit(
        f"error: batch.json declares {len(units)} units, expected exactly "
        f"{expected_units}. Rejecting only an empty list would let a deleted "
        "unit pass as a green run. If a unit was deliberately added or "
        "removed, update EXPECTED_UNITS in verify.sh."
    )

allowed_statuses = {"crate_verified", "selected_unit_verified"}
total_sources = 0
for unit in units:
    req = pathlib.Path(unit["request"])
    unit_name = req.parent.name
    receipt_path = receipts_dir / f"{unit_name}.receipt.json"
    if not receipt_path.is_file():
        raise SystemExit(f"error: missing receipt {receipt_path}")
    data = json.loads(receipt_path.read_text())
    status = data.get("status")
    taint = data.get("taint_reasons", None)
    axioms = data.get("audit", {}).get("axioms", [])
    if status not in allowed_statuses:
        raise SystemExit(f"error: {unit_name} status={status!r} (expected one of {sorted(allowed_statuses)})")
    if taint != []:
        raise SystemExit(f"error: {unit_name} is tainted: taint_reasons={taint!r}")
    if any(a not in {"propext", "Quot.sound"} for a in axioms):
        raise SystemExit(f"error: {unit_name} uses unexpected axioms: {axioms!r}")

    # Bind the receipt to the sources it claims to cover. Without this, the
    # checked-in receipts are an unvalidated artifact: a kernel could be edited
    # and the stale receipt would still satisfy the status/taint/axiom checks
    # above.
    #
    # Schema: receipt `sources[]` entries carry `relative_path` (NOT `path`),
    # resolved against the request's `compilation.source_root`, which is itself
    # relative to the request.json directory. An earlier version of this gate
    # looked for a `path` key, matched nothing, and so passed vacuously while
    # printing a reassuring message -- hence the explicit "verified 0 sources"
    # failure below. A gate that cannot prove it checked something is not a
    # gate.
    #
    # Deliberately NOT `capture_sha256`: two runs over byte-identical sources
    # produce different capture digests, so gating on it would flake.
    req_abs = (batch_path.parent / req).resolve()
    rq = json.loads(req_abs.read_text())
    src_root = (
        req_abs.parent / rq.get("compilation", {}).get("source_root", ".")
    ).resolve()

    checked = 0
    for src in data.get("sources") or []:
        rel = src.get("relative_path")
        want = src.get("sha256")
        if not rel or not want:
            raise SystemExit(
                f"error: {unit_name} receipt has a sources[] entry without "
                f"relative_path/sha256: {src!r} -- schema changed, update "
                "this gate rather than skipping the entry"
            )
        p = (src_root / rel).resolve()
        if not p.is_file():
            raise SystemExit(
                f"error: {unit_name} receipt names a source that no longer "
                f"exists: {p}"
            )
        got = hashlib.sha256(p.read_bytes()).hexdigest()
        if got != want:
            raise SystemExit(
                f"error: {unit_name} receipt is STALE -- {rel} has changed "
                f"since the proof ran (recorded {want[:16]}..., on disk "
                f"{got[:16]}...). Re-run verification; do not ship a receipt "
                "that does not cover the shipped source."
            )
        checked += 1

    if checked == 0:
        raise SystemExit(
            f"error: {unit_name} receipt declared no verifiable sources. "
            "Refusing to report a source-digest check that verified nothing."
        )
    total_sources += checked

print(
    f"      All {len(units)}/{expected_units} Anneal Receipt v3 files verified "
    f"with taint_reasons=[]; {total_sources} source digest(s) match the "
    "working tree."
)
PY
else
  echo "[2/5] Skipped Anneal MIR batch (--protocols-only)."
  echo "[3/5] Skipped Receipt v3 audit (--protocols-only)."
fi

# ---------------------------------------------------------------------------
# 4. Mechanized Lean 4 Distributed Protocol & Crash-Recovery Proofs
# ---------------------------------------------------------------------------
resolve_lean_bin() {
  if [[ -n "${LEAN_BIN:-}" && -x "${LEAN_BIN}" ]]; then
    echo "${LEAN_BIN}"
    return 0
  fi
  local cache_root="${XDG_CACHE_HOME:-${HOME}/.cache}/anneal/toolchain"
  if [[ -d "${cache_root}" ]]; then
    local candidate
    candidate="$(find "${cache_root}" -maxdepth 4 -type f -path '*/lean/bin/lean' 2>/dev/null | head -n 1 || true)"
    if [[ -n "${candidate}" && -x "${candidate}" ]]; then
      echo "${candidate}"
      return 0
    fi
  fi
  if command -v lean >/dev/null 2>&1; then
    command -v lean
    return 0
  fi
  return 1
}

if ! LEAN_EXE="$(resolve_lean_bin)"; then
  echo "error: Lean 4 compiler not found (set LEAN_BIN or run 'cargo anneal setup')." >&2
  exit 2
fi

LEAN_BIN_DIR="$(cd "$(dirname "${LEAN_EXE}")" && pwd)"
PROTO_BUILD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/kiseki-protocols-olean.XXXXXX")"
cleanup() {
  rm -rf "${PROTO_BUILD_DIR}"
}
trap cleanup EXIT

export PATH="${LEAN_BIN_DIR}:${PATH}"
LEAN_LIBDIR="$("${LEAN_EXE}" --print-libdir)"
export LEAN_PATH="${PROTO_BUILD_DIR}:${LEAN_LIBDIR}/lean:${LEAN_LIBDIR}"

# Independent kernel replay is the STRONGEST claim this suite makes -- that
# each protocol theorem survives re-checking by a kernel other than Lean's
# own. A missing binary must therefore fail the suite, not silently downgrade
# it. This was previously a bare `if [[ -x ... ]]` around the replay block, so
# an absent leanexport/nanoda_bin skipped replay with no warning while the
# script still printed "Formal verification suite passed."
#
# Checked up front rather than at the replay site so a missing toolchain fails
# in seconds instead of after several minutes of Lean elaboration.
#
# KISEKI_ALLOW_MISSING_KERNEL_REPLAY=1 permits local iteration without the full
# toolchain. It is reported loudly and must never be set in CI.
REPLAY_OK=0
REPLAY_AVAILABLE=0
if [[ -x "${LEAN_BIN_DIR}/leanexport" && -x "${LEAN_BIN_DIR}/nanoda_bin" ]]; then
  REPLAY_AVAILABLE=1
elif [[ "${KISEKI_ALLOW_MISSING_KERNEL_REPLAY:-0}" == "1" ]]; then
  echo "      WARNING: independent nanoda_bin kernel replay will be SKIPPED --" >&2
  echo "      KISEKI_ALLOW_MISSING_KERNEL_REPLAY=1 is set. Protocol theorems will" >&2
  echo "      be elaborated and axiom-audited but NOT independently replayed." >&2
  echo "      Do not report this run as fully verified." >&2
else
  echo "error: independent kernel replay unavailable -- expected both:" >&2
  echo "         ${LEAN_BIN_DIR}/leanexport" >&2
  echo "         ${LEAN_BIN_DIR}/nanoda_bin" >&2
  echo "       Run 'cargo anneal setup' to provision the pinned toolchain." >&2
  echo "       To iterate locally without replay (never in CI), set" >&2
  echo "       KISEKI_ALLOW_MISSING_KERNEL_REPLAY=1." >&2
  exit 2
fi

PROTOCOL_MODULES=(
  DecoupledAckRaft
  ChunkRefcountConvergence
  HydratorCompactionGap
  TopologyDrainAndMerge
  SlabCompactorTiering
  KeyEnvelopeSeparation
  NativeGatewaySemantics
  AdvisoryIsolation
  BootOrderAndPlacement
  CompositionOverlayAndCache
  AllProtocols
)

# The mechanized theorem (specs/theorem.md, Phase 23). Compiled in dependency
# order into the same build dir, audited by the same axiom gate, replayed by
# the same nanoda_bin run (exported from the TheoremAll umbrella).
THEOREM_MODULES=(
  TheoremModel
  TheoremFailure
  TheoremClauses
  TheoremReference
  TheoremInvariant
  TheoremPreservation
  TheoremSatisfiable
  TheoremWitness
  TheoremLemmas
  TheoremDerivation
  TheoremRefLemmas
  TheoremBridge
  BridgeDecoupledAckRaft
  BridgeChunkRefcountConvergence
  BridgeBootOrderAndPlacement
  BridgeHydratorCompactionGap
  BridgeCompositionOverlayAndCache
  BridgeTopologyDrainAndMerge
  BridgeSlabCompactorTiering
  BridgeNativeGatewaySemantics
  BridgeViewPinKernel
  BridgeAuditPolicyKernel
  BridgeLogShardKernel
  TheoremCrypto
  TheoremNLemmas
  TheoremNDerivation
  TheoremNReference
  TheoremAccess
  TheoremZLemmas
  TheoremZDerivation
  TheoremZReference
  TheoremProgress
  TheoremMain
  BridgeKeyEnvelopeSeparation
  BridgeAdvisoryIsolation
  BridgeTenantPolicyKernel
  BridgeClientCacheKernel
  BridgeKeyEpochDedupKernel
  BridgeCrushPlacementKernel
  BridgeReclaimFenceKernel
  BridgeShardRangeKernel
  BridgeRightsKernel
  BridgeAuditRetentionKernel
  BridgeNodeDrainKernel
  TheoremAll
)

# Single source of truth for the audited protocol theorem set: this list
# drives BOTH the expected `#print axioms` count in step 4's audit AND the
# independent nanoda_bin kernel replay below. Adding a theorem here without a
# matching `#print axioms` directive in AllProtocols.lean (or vice versa)
# fails the audit rather than silently widening or narrowing the claim.
REPLAY_DECLS=(
  Kiseki.Protocols.DecoupledAckRaft.quorum_intersection_nonempty
  Kiseki.Protocols.DecoupledAckRaft.acked_write_survives_in_every_recovery_quorum
  Kiseki.Protocols.DecoupledAckRaft.committed_log_entry_immutable
  Kiseki.Protocols.DecoupledAckRaft.step_preserves_invariant
  Kiseki.Protocols.DecoupledAckRaft.posix_sync_commit_immediately_visible
  Kiseki.Protocols.DecoupledAckRaft.replica_logs_prefix_comparable
  Kiseki.Protocols.DecoupledAckRaft.acked_intent_held_by_live_replica
  Kiseki.Protocols.DecoupledAckRaft.intent_kept_or_logged
  Kiseki.Protocols.DecoupledAckRaft.step_preserves_quorum_invariant
  Kiseki.Protocols.DecoupledAckRaft.witness_ack_crash_incorporate_replicate
  Kiseki.Protocols.DecoupledAckRaft.ack_below_quorum_is_lost
  Kiseki.Protocols.ChunkRefcountConvergence.applyTrace_preserves_digest
  Kiseki.Protocols.ChunkRefcountConvergence.refcount_converges_order_independently
  Kiseki.Protocols.ChunkRefcountConvergence.early_decrement_commutes_with_create
  Kiseki.Protocols.ChunkRefcountConvergence.gc_eligible_iff_zero_net_refs_and_no_holds
  Kiseki.Protocols.HydratorCompactionGap.empty_read_deltas_never_false_halts
  Kiseki.Protocols.HydratorCompactionGap.positive_gap_evidence_halts
  Kiseki.Protocols.HydratorCompactionGap.batch_commit_preserves_replay_prefix
  Kiseki.Protocols.HydratorCompactionGap.halt_noninterference_across_shards
  Kiseki.Protocols.HydratorCompactionGap.transient_error_alarms_and_never_advances
  Kiseki.Protocols.HydratorCompactionGap.base_install_clears_halt
  Kiseki.Protocols.HydratorCompactionGap.base_install_never_regresses
  Kiseki.Protocols.TopologyDrainAndMerge.stepMigration_preserves_rf_floor
  Kiseki.Protocols.TopologyDrainAndMerge.eviction_implies_all_shards_replaced_and_at_rf
  Kiseki.Protocols.TopologyDrainAndMerge.stepGrowth_keeps_majority
  Kiseki.Protocols.TopologyDrainAndMerge.change_has_majority
  Kiseki.Protocols.TopologyDrainAndMerge.replace_keeps_size
  Kiseki.Protocols.TopologyDrainAndMerge.stepGrowth_keeps_counts
  Kiseki.Protocols.TopologyDrainAndMerge.second_question
  Kiseki.Protocols.TopologyDrainAndMerge.promote_half
  Kiseki.Protocols.TopologyDrainAndMerge.replace_needs_the_second_question
  Kiseki.Protocols.TopologyDrainAndMerge.vote_before_catch_up_breaks_majority
  Kiseki.Protocols.TopologyDrainAndMerge.split_range_exact_partition
  Kiseki.Protocols.TopologyDrainAndMerge.mergeDeltasByHlc_preserves_sorted
  Kiseki.Protocols.TopologyDrainAndMerge.inline_redb_gc_preserves_all_live_deltas
  Kiseki.Protocols.TopologyDrainAndMerge.topology_event_or_lag_always_evicts_affected_layout
  Kiseki.Protocols.SlabCompactorTiering.cold_flip_implies_slab_durable
  Kiseki.Protocols.SlabCompactorTiering.cold_flip_implies_hot_durable
  Kiseki.Protocols.SlabCompactorTiering.evict_implies_cold_and_durable
  Kiseki.Protocols.SlabCompactorTiering.slab_deletable_head_unreferenced
  Kiseki.Protocols.KeyEnvelopeSeparation.plaintext_never_persists
  Kiseki.Protocols.KeyEnvelopeSeparation.persisted_is_sealed_and_authenticated
  Kiseki.Protocols.KeyEnvelopeSeparation.internal_wire_never_carries_plaintext
  Kiseki.Protocols.KeyEnvelopeSeparation.splice_into_other_envelope_fails
  Kiseki.Protocols.KeyEnvelopeSeparation.compaction_carries_payload_opaquely
  Kiseki.Protocols.KeyEnvelopeSeparation.enforcement_is_payload_independent
  Kiseki.Protocols.KeyEnvelopeSeparation.tenant_cannot_read_other_tenant_keys
  Kiseki.Protocols.KeyEnvelopeSeparation.emitted_log_has_no_key_material
  Kiseki.Protocols.KeyEnvelopeSeparation.release_zeroizes
  Kiseki.Protocols.KeyEnvelopeSeparation.composition_has_exactly_one_tenant
  Kiseki.Protocols.NativeGatewaySemantics.unfsynced_write_not_visible
  Kiseki.Protocols.NativeGatewaySemantics.follower_behind_own_fsync_routes_to_leader
  Kiseki.Protocols.NativeGatewaySemantics.cross_shard_rename_is_exdev
  Kiseki.Protocols.NativeGatewaySemantics.posix_handle_pinned_to_open_time_mode
  Kiseki.Protocols.NativeGatewaySemantics.object_read_independent_of_later_flip
  Kiseki.Protocols.NativeGatewaySemantics.dispatched_op_audits_exactly_once
  Kiseki.Protocols.NativeGatewaySemantics.both_redirects_forward_the_append
  Kiseki.Protocols.NativeGatewaySemantics.every_topology_event_strictly_increases_version
  Kiseki.Protocols.NativeGatewaySemantics.handle_token_invalid_as_upload_id
  Kiseki.Protocols.NativeGatewaySemantics.topology_leaks_no_foreign_shard
  Kiseki.Protocols.NativeGatewaySemantics.renew_does_not_audit_but_is_metered
  Kiseki.Protocols.NativeGatewaySemantics.concurrent_acquire_is_rejected
  Kiseki.Protocols.NativeGatewaySemantics.no_app_data_without_attestation_first
  Kiseki.Protocols.NativeGatewaySemantics.plaintext_never_on_unencrypted_binding
  Kiseki.Protocols.NativeGatewaySemantics.admitted_request_has_exactly_one_tenant
  Kiseki.Protocols.AdvisoryIsolation.advisory_failure_never_blocks
  Kiseki.Protocols.AdvisoryIsolation.advisory_failure_never_delays
  Kiseki.Protocols.AdvisoryIsolation.workflow_has_exactly_one_workload
  Kiseki.Protocols.AdvisoryIsolation.invalid_cert_denies_every_operation
  Kiseki.Protocols.AdvisoryIsolation.reregistration_is_rejected
  Kiseki.Protocols.AdvisoryIsolation.hint_overridden_on_retention_hold
  Kiseki.Protocols.AdvisoryIsolation.admitted_request_has_only_admissible_fields
  Kiseki.Protocols.BootOrderAndPlacement.freshness_bound_is_refresh_plus_tolerance
  Kiseki.Protocols.BootOrderAndPlacement.within_bound_is_fresh
  Kiseki.Protocols.BootOrderAndPlacement.boot_opening_catalog_store_first_is_rejected
  Kiseki.Protocols.BootOrderAndPlacement.raft_log_is_exempt_from_boot_order
  Kiseki.Protocols.BootOrderAndPlacement.strict_without_matching_device_fails_to_start
  Kiseki.Protocols.BootOrderAndPlacement.distinct_derivations_stay_distinguishable
  Kiseki.Protocols.BootOrderAndPlacement.cannot_move_while_prior_path_nonempty
  Kiseki.Protocols.BootOrderAndPlacement.no_metadata_device_raises_persistent_error
  Kiseki.Protocols.BootOrderAndPlacement.over_hard_limit_refuses_inline_writes
  Kiseki.Protocols.CompositionOverlayAndCache.read_after_write_sees_the_write
  Kiseki.Protocols.CompositionOverlayAndCache.double_spawn_for_same_shard_refused
  Kiseki.Protocols.CompositionOverlayAndCache.distinct_shard_registers_successfully
  Kiseki.Protocols.CompositionOverlayAndCache.scrub_wipes_every_orphan
  Kiseki.Protocols.CompositionOverlayAndCache.threshold_changes_apply_prospectively_only
  Kiseki.Protocols.CompositionOverlayAndCache.writable_shared_mmap_is_enotsup
  Kiseki.Protocols.CompositionOverlayAndCache.ds_crash_recovery_is_a_noop
  Kiseki.Protocols.all_protocols_verified
  Kiseki.Theorem.reference_satisfies
  Kiseki.Theorem.witness
  Kiseki.Theorem.Cfg.quorum_const
  Kiseki.Theorem.F2_const
  Kiseki.Theorem.safety_from_lemmas
  Kiseki.Theorem.reference_lemmas
  Kiseki.Theorem.kiseki_safety
  Kiseki.Theorem.reference_satisfies_all
  Kiseki.Theorem.n_from_lemmas
  Kiseki.Theorem.ref_NLemmas
  Kiseki.Theorem.n_witness
  Kiseki.Theorem.names_item_is_needed
  Kiseki.Theorem.rev1_breaks_N
  Kiseki.Theorem.rev1_other_lemmas
  Kiseki.Theorem.clause_Z
  Kiseki.Theorem.policy_narrows
  Kiseki.Theorem.admin_only_rights
  Kiseki.Theorem.closed_directory
  Kiseki.Theorem.unidentified_least
  Kiseki.Theorem.unknown_groups_least
  Kiseki.Theorem.ref_ZLemmas
  Kiseki.Theorem.z_witness
  Kiseki.Theorem.everybody_breaks_Z
  Kiseki.Theorem.open_other_lemmas
  Kiseki.Theorem.policy_falsifies_no_clause
  Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L3
  Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L5
  Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_CS1_ack
  Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_V2_watermark
  Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L1
  Kiseki.Theorem.BridgeDecoupledAckRaft.bridge_I_L2
  Kiseki.Theorem.BridgeDecoupledAckRaft.witness_meets_bridge_hypotheses
  Kiseki.Theorem.BridgeDecoupledAckRaft.quorum_meets_each_set
  Kiseki.Theorem.BridgeDecoupledAckRaft.swap_is_seen
  Kiseki.Theorem.BridgeChunkRefcountConvergence.bridge_I_C2
  Kiseki.Theorem.BridgeChunkRefcountConvergence.coupled_admits_deletion
  Kiseki.Theorem.BridgeBootOrderAndPlacement.cp_move_supports_I_X3
  Kiseki.Theorem.BridgeBootOrderAndPlacement.move_without_guard_falsifies_I_X3
  Kiseki.Theorem.BridgeBootOrderAndPlacement.ordinary_restart_meets_hypotheses
  Kiseki.Theorem.BridgeHydratorCompactionGap.hydrator_store_I_X3
  Kiseki.Theorem.BridgeHydratorCompactionGap.hydrator_views_I_V2
  Kiseki.Theorem.BridgeHydratorCompactionGap.advance_without_apply_breaks_refinement
  Kiseki.Theorem.BridgeHydratorCompactionGap.witness_commits
  Kiseki.Theorem.BridgeCompositionOverlayAndCache.overlay_store_I_V2
  Kiseki.Theorem.BridgeCompositionOverlayAndCache.redb_first_read_breaks_refinement
  Kiseki.Theorem.BridgeCompositionOverlayAndCache.inline_threshold_I_L3
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.drain_I_N3_quorum
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.drain_witness
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.real_drain_valid
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.growth_I_L15_quorum
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.growth_I_A1_quorum
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.growth_witness
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.hollow_growth_breaks_I_L15
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.old_set_counts_for_I_L15
  Kiseki.Theorem.BridgeTopologyDrainAndMerge.three_of_five_and_of_four
  Kiseki.Theorem.BridgeSlabCompactorTiering.bridge_I_C2
  Kiseki.Theorem.BridgeSlabCompactorTiering.bridge_I_V4
  Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_V5
  Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_A7_policy
  Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_NG7
  Kiseki.Theorem.BridgeNativeGatewaySemantics.bridge_I_NG23
  Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V4
  Kiseki.Theorem.BridgeViewPinKernel.bridge_I_CS2
  Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V3
  Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V5
  Kiseki.Theorem.BridgeAuditPolicyKernel.bridge_I_A1_append_only
  Kiseki.Theorem.BridgeAuditPolicyKernel.bridge_I_A2
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L4_retention
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L4_members
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_V2
  Kiseki.Theorem.BridgeLogShardKernel.witness_members_admit
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_V1_members
  Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_K9
  Kiseki.Theorem.BridgeReclaimFenceKernel.bridge_I_C2
  Kiseki.Theorem.BridgeReclaimFenceKernel.bridge_I_C2b_sweep
  Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_T1
  Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_K15
  Kiseki.Theorem.BridgeClientCacheKernel.bridge_I_CC12
  Kiseki.Theorem.BridgeKeyEpochDedupKernel.bridge_I_K10
  Kiseki.Theorem.BridgeKeyEpochDedupKernel.bridge_I_K6
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_CS1_kernel
  Kiseki.Theorem.BridgeCrushPlacementKernel.bridge_I_L5
  Kiseki.Theorem.BridgeReclaimFenceKernel.bridge_I_C2b
  Kiseki.Theorem.BridgeReclaimFenceKernel.fence_refuses_under_hold
  Kiseki.Theorem.BridgeShardRangeKernel.bridge_I_L14
  Kiseki.Theorem.BridgeShardRangeKernel.bridge_I_L17
  Kiseki.Theorem.BridgeShardRangeKernel.split_halves_partition
  Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc2
  Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc3
  Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc4
  Kiseki.Theorem.BridgeRightsKernel.bridge_I_Acc5
  Kiseki.Theorem.BridgeRightsKernel.policy_says_what_it_says
  Kiseki.Theorem.BridgeRightsKernel.policy_least
  Kiseki.Theorem.BridgeRightsKernel.rights_kernel_least
  Kiseki.Theorem.BridgeAuditRetentionKernel.bridge_I_A8
  Kiseki.Theorem.BridgeAuditRetentionKernel.nothing_leaves_under_a_hold
  Kiseki.Theorem.BridgeNodeDrainKernel.floor_holds
  Kiseki.Theorem.BridgeNodeDrainKernel.bridge_I_N3
  Kiseki.Theorem.BridgeNodeDrainKernel.real_drain_by_floor
  Kiseki.Theorem.BridgeNodeDrainKernel.least_const
  Kiseki.Theorem.BridgeNodeDrainKernel.floor_refuses_below_rf
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_X3
  Kiseki.Theorem.BridgeLogShardKernel.quorumOf_const
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L3
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L16
  Kiseki.Theorem.BridgeLogShardKernel.witness_incorporation
  Kiseki.Theorem.BridgeLogShardKernel.bridge_I_C2_kernel
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_K1
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_L7
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_K2
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_K4
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.bridge_I_T3
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.witness
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.plaintext_image_not_confined
  Kiseki.Theorem.BridgeKeyEnvelopeSeparation.unfiltered_log_not_wrapped
  Kiseki.Theorem.BridgeAdvisoryIsolation.bridge_WA5
  Kiseki.Theorem.BridgeAdvisoryIsolation.bridge_K4
  Kiseki.Theorem.BridgeAdvisoryIsolation.bridge_K10
  Kiseki.Theorem.BridgeAdvisoryIsolation.wa5_witness
  Kiseki.Theorem.BridgeAdvisoryIsolation.payload_kept_out_by_admission
  Kiseki.Theorem.BridgeAdvisoryIsolation.module_P_iff_one_aux
  Kiseki.Theorem.BridgeAdvisoryIsolation.hypotheses_bite
)
PROTOCOL_DECLS=()
THEOREM_DECLS=()
for decl in "${REPLAY_DECLS[@]}"; do
  case "${decl}" in
    Kiseki.Theorem.*) THEOREM_DECLS+=("${decl}") ;;
    *) PROTOCOL_DECLS+=("${decl}") ;;
  esac
done

echo "[4/5] Verifying Lean 4 distributed protocol & crash-recovery proofs (${#PROTOCOL_MODULES[@]} modules, ${#PROTOCOL_DECLS[@]} theorems) and the mechanized theorem (${#THEOREM_MODULES[@]} modules, ${#THEOREM_DECLS[@]} theorems)..."
AXIOM_LOG="${PROTO_BUILD_DIR}/axioms.log"
: > "${AXIOM_LOG}"

# A failed compile must say so. The log lives in PROTO_BUILD_DIR, which the
# exit trap deletes, so under `set -e` a bare failure printed nothing but the
# step header (Phase 24 step 2: a module listed before one it imports).
compile_lean_module() {
  local dir="$1" mod="$2"
  if ! "${LEAN_EXE}" -DwarningAsError=true \
      -o "${PROTO_BUILD_DIR}/${mod}.olean" \
      "${SCRIPT_DIR}/${dir}/${mod}.lean" >> "${AXIOM_LOG}" 2>&1; then
    echo "error: ${dir}/${mod}.lean failed to compile (modules build in list order;" >&2
    echo "       a module must come after every module it imports). Log tail:" >&2
    tail -n 40 "${AXIOM_LOG}" >&2
    exit 1
  fi
}
for mod in "${PROTOCOL_MODULES[@]}"; do
  compile_lean_module protocols "${mod}"
done
for mod in "${THEOREM_MODULES[@]}"; do
  compile_lean_module theorem "${mod}"
done

# Kernel => lemma bridges (theorem/Bridge*Kernel.lean) restate Anneal unit
# predicates instead of importing them: every unit's spec is a module named
# `Spec` declaring `Spec.specs`, so no one environment can import two. Here
# Lean checks each restatement against the unit's own Spec.lean -- the file
# step [2/5] proves the Rust against -- by `rfl`, in one environment per
# (unit, bridge) pair. kernel-bridge-sync.py's byte comparison is only the
# fast pre-check `make` runs; this is the binding one. A marker with no
# matching unit definition fails here, it does not pass.
ANNEAL_PREBUILT="$(cd "${LEAN_BIN_DIR}/../.." && pwd)/share/anneal/prebuilt/lib"
if [[ ! -d "${ANNEAL_PREBUILT}/Trusted" ]]; then
  echo "error: Anneal prebuilt library not found at ${ANNEAL_PREBUILT} (needed to compile unit Spec.lean files)." >&2
  exit 2
fi
LINK_DIR="${PROTO_BUILD_DIR}/kernel-links"
LINK_LOG="${PROTO_BUILD_DIR}/kernel-links.log"
if ! python3 "${SCRIPT_DIR}/kernel-bridge-sync.py" --emit-links "${LINK_DIR}/src" > "${LINK_DIR}.lst"; then
  echo "error: could not generate the kernel-bridge link files." >&2
  exit 1
fi
link_files=0
link_preds=0
while read -r unit file; do
  udir="${LINK_DIR}/units/${unit}"
  if [[ ! -f "${udir}/Spec.olean" ]]; then
    mkdir -p "${udir}"
    if ! LEAN_PATH="${udir}:${ANNEAL_PREBUILT}:${LEAN_LIBDIR}/lean:${LEAN_LIBDIR}" \
        "${LEAN_EXE}" -o "${udir}/Spec.olean" "${SCRIPT_DIR}/${unit}/Spec.lean" >> "${LINK_LOG}" 2>&1; then
      echo "error: ${unit}/Spec.lean failed to compile outside Anneal. Log tail:" >&2
      tail -n 40 "${LINK_LOG}" >&2
      exit 1
    fi
  fi
  if ! LEAN_PATH="${udir}:${PROTO_BUILD_DIR}:${ANNEAL_PREBUILT}:${LEAN_LIBDIR}/lean:${LEAN_LIBDIR}" \
      "${LEAN_EXE}" -DwarningAsError=true "${file}" >> "${LINK_LOG}" 2>&1; then
    echo "error: a kernel bridge restates a predicate that is not ${unit}'s ($(basename "${file}")). Log tail:" >&2
    tail -n 40 "${LINK_LOG}" >&2
    exit 1
  fi
  link_files=$((link_files + 1))
  link_preds=$((link_preds + $(grep -c '^example' "${file}")))
done < "${LINK_DIR}.lst"
if [[ "${link_files}" -eq 0 ]]; then
  echo "error: no kernel-bridge link files were checked." >&2
  exit 1
fi
echo "      Linked ${link_preds} restated kernel predicates to their Anneal unit specs by rfl (${link_files} unit/bridge pairs)."

if grep -q "sorryAx" "${AXIOM_LOG}"; then
  echo "error: sorryAx detected in distributed protocol proofs:" >&2
  cat "${AXIOM_LOG}" >&2
  exit 1
fi

python3 - "${AXIOM_LOG}" "${#REPLAY_DECLS[@]}" <<'PY'
import pathlib
import re
import sys

raw_lines = pathlib.Path(sys.argv[1]).read_text().splitlines()
lines = []
for raw in raw_lines:
    if not raw.strip():
        continue
    if raw.startswith(" ") and lines:
        lines[-1] = lines[-1] + " " + raw.strip()
    else:
        lines.append(raw.strip())
allowed = {"propext", "Quot.sound"}
checked = 0
for ln in lines:
    if ln.endswith("does not depend on any axioms"):
        checked += 1
        continue
    m = re.match(r"^'[^']+' depends on axioms: \[([^\]]+)\]$", ln)
    if not m:
        raise SystemExit(f"error: unexpected Lean diagnostic/axiom line: {ln}")
    axs = {a.strip() for a in m.group(1).split(",") if a.strip()}
    extra = axs - allowed
    if extra:
        raise SystemExit(f"error: non-standard axiom(s) {sorted(extra)} in line: {ln}")
    checked += 1

expected = int(sys.argv[2])
if checked != expected:
    raise SystemExit(
        f"error: expected exactly {expected} audited theorems, got {checked}. "
        "A floor would let deleted theorems pass silently; this count is pinned to the "
        "`#print axioms` directives in protocols/AllProtocols.lean and theorem/TheoremAll.lean "
        "and to the nanoda_bin replay list in verify.sh. If you added or removed a theorem, "
        "update both."
    )
print(f"      Audited {checked} protocol + theorem declarations (0 sorryAx, constructive axioms <= {{propext, Quot.sound}}).")
PY

if [[ "${REPLAY_AVAILABLE}" == "1" ]]; then
  cat > "${PROTO_BUILD_DIR}/nanoda_config.json" <<'EOF'
{
  "use_stdin": true,
  "permitted_axioms": [
    "propext",
    "Quot.sound"
  ],
  "unpermitted_axiom_hard_error": false,
  "nat_extension": true,
  "string_extension": true,
  "print_success_message": false
}
EOF
  "${LEAN_BIN_DIR}/leanexport" AllProtocols -- "${PROTOCOL_DECLS[@]}" \
    | "${LEAN_BIN_DIR}/nanoda_bin" "${PROTO_BUILD_DIR}/nanoda_config.json" >/dev/null
  "${LEAN_BIN_DIR}/leanexport" TheoremAll -- "${THEOREM_DECLS[@]}" \
    | "${LEAN_BIN_DIR}/nanoda_bin" "${PROTO_BUILD_DIR}/nanoda_config.json" >/dev/null
  REPLAY_OK=1
  echo "      Independent nanoda_bin kernel replay passed."
fi

# ---------------------------------------------------------------------------
# 5. Kernel Reachability Gate
# ---------------------------------------------------------------------------
# A receipt proves a theorem about a function body; it says nothing about
# whether production code ever calls that body. A verified kernel function
# with no caller is a valid proof guarding unreachable code. This gate keeps
# the orphan set from growing silently.
echo "[5/5] Checking verified kernel functions are reachable from production..."
python3 "${SCRIPT_DIR}/kernel-coverage.py"

# Completion sentinel. CI greps for the full-suite string, so the
# --protocols-only variant MUST NOT emit it: that flag skips steps 2-3
# entirely, and a partial run previously printed the same line as a full one,
# making "MIR units verified" indistinguishable from "MIR units skipped".
if [[ "${PROTOCOLS_ONLY}" == "1" ]]; then
  echo "Protocol-only verification passed (Anneal MIR units SKIPPED; not a full-suite pass)."
elif [[ "${REPLAY_OK}" == "1" ]]; then
  echo "Formal verification suite passed (independent kernel replay included)."
else
  echo "Formal verification suite passed WITHOUT independent kernel replay (see warning above)."
fi
