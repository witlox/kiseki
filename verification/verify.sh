#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

PROTOCOLS_ONLY=0
if [[ "${1:-}" == "--protocols-only" ]]; then
  PROTOCOLS_ONLY=1
  shift
fi

# ---------------------------------------------------------------------------
# 1. Zero-Duplication Gate: zero standalone/copied .rs files in verification/
# ---------------------------------------------------------------------------
RS_COUNT="$(find "${SCRIPT_DIR}" -type f -name '*.rs' | wc -l | tr -d ' ')"
if [[ "${RS_COUNT}" != "0" ]]; then
  echo "error: zero-duplication invariant violated — found ${RS_COUNT} .rs file(s) under ${SCRIPT_DIR}:" >&2
  find "${SCRIPT_DIR}" -type f -name '*.rs' >&2
  exit 1
fi
echo "[1/4] Zero-duplication check passed (0 .rs files in verification/)."

# ---------------------------------------------------------------------------
# 2. In-Place Rust MIR Verification via Anneal (24 live production units)
# ---------------------------------------------------------------------------
if [[ "${PROTOCOLS_ONLY}" == "0" ]]; then
  if [[ -n "${CARGO_ANNEAL:-}" ]]; then
    ANNEAL_BIN="${CARGO_ANNEAL}"
  elif command -v cargo-anneal >/dev/null 2>&1; then
    ANNEAL_BIN="cargo-anneal"
  else
    echo "error: cargo-anneal not found in PATH (or CARGO_ANNEAL env var)." >&2
    echo "Install via: cargo install --git https://github.com/google/anneal --tag v0.2.0-alpha.17 cargo-anneal && cargo anneal setup" >&2
    exit 2
  fi

  mkdir -p "${SCRIPT_DIR}/receipts"

  echo "[2/4] Running Anneal in-place MIR batch verification (batch.json)..."
  "${ANNEAL_BIN}" anneal verify \
    --batch "${SCRIPT_DIR}/batch.json" \
    --batch-jobs "${ANNEAL_BATCH_JOBS:-4}" \
    "$@"

  # -------------------------------------------------------------------------
  # 3. Cryptographic Receipt v3 Audit (24/24 verified & untainted)
  # -------------------------------------------------------------------------
  echo "[3/4] Auditing Receipt v3 artifacts for zero taint..."
  python3 - "${SCRIPT_DIR}/batch.json" "${SCRIPT_DIR}/receipts" <<'PY'
import json
import pathlib
import sys

batch_path = pathlib.Path(sys.argv[1])
receipts_dir = pathlib.Path(sys.argv[2])
batch = json.loads(batch_path.read_text())
units = batch.get("units", [])
if not units:
    raise SystemExit("error: batch.json contains zero units")

allowed_statuses = {"crate_verified", "selected_unit_verified"}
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

print(f"      All {len(units)}/{len(units)} Anneal Receipt v3 files verified with taint_reasons=[].")
PY
else
  echo "[2/4] Skipped Anneal MIR batch (--protocols-only)."
  echo "[3/4] Skipped Receipt v3 audit (--protocols-only)."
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

PROTOCOL_MODULES=(
  DecoupledAckRaft
  ChunkRefcountConvergence
  BlockJournalCrash
  HydratorCompactionGap
  TopologyDrainAndMerge
  AllProtocols
)

echo "[4/4] Verifying Lean 4 distributed protocol & crash-recovery proofs (${#PROTOCOL_MODULES[@]} modules)..."
AXIOM_LOG="${PROTO_BUILD_DIR}/axioms.log"
: > "${AXIOM_LOG}"

for mod in "${PROTOCOL_MODULES[@]}"; do
  "${LEAN_EXE}" -DwarningAsError=true \
    -o "${PROTO_BUILD_DIR}/${mod}.olean" \
    "${SCRIPT_DIR}/protocols/${mod}.lean" >> "${AXIOM_LOG}" 2>&1
done

if grep -q "sorryAx" "${AXIOM_LOG}"; then
  echo "error: sorryAx detected in distributed protocol proofs:" >&2
  cat "${AXIOM_LOG}" >&2
  exit 1
fi

python3 - "${AXIOM_LOG}" <<'PY'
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

if checked < 23:
    raise SystemExit(f"error: expected >= 23 audited protocol theorems, got {checked}")
print(f"      Audited {checked} protocol theorems (0 sorryAx, constructive axioms <= {{propext, Quot.sound}}).")
PY

if [[ -x "${LEAN_BIN_DIR}/leanexport" && -x "${LEAN_BIN_DIR}/nanoda_bin" ]]; then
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
  "${LEAN_BIN_DIR}/leanexport" AllProtocols -- \
    Kiseki.Protocols.DecoupledAckRaft.quorum_intersection_nonempty \
    Kiseki.Protocols.DecoupledAckRaft.acked_write_survives_in_every_recovery_quorum \
    Kiseki.Protocols.DecoupledAckRaft.committed_log_entry_immutable \
    Kiseki.Protocols.DecoupledAckRaft.step_preserves_invariant \
    Kiseki.Protocols.DecoupledAckRaft.posix_sync_commit_immediately_visible \
    Kiseki.Protocols.ChunkRefcountConvergence.applyTrace_preserves_digest \
    Kiseki.Protocols.ChunkRefcountConvergence.refcount_converges_order_independently \
    Kiseki.Protocols.ChunkRefcountConvergence.early_decrement_commutes_with_create \
    Kiseki.Protocols.ChunkRefcountConvergence.gc_eligible_iff_zero_net_refs_and_no_holds \
    Kiseki.Protocols.BlockJournalCrash.applyOp_idempotent \
    Kiseki.Protocols.BlockJournalCrash.crash_mid_apply_recovery_exact \
    Kiseki.Protocols.BlockJournalCrash.replay_batch_idempotent \
    Kiseki.Protocols.HydratorCompactionGap.empty_read_deltas_never_false_halts \
    Kiseki.Protocols.HydratorCompactionGap.positive_gap_evidence_halts \
    Kiseki.Protocols.HydratorCompactionGap.batch_commit_preserves_replay_prefix \
    Kiseki.Protocols.HydratorCompactionGap.halt_noninterference_across_shards \
    Kiseki.Protocols.HydratorCompactionGap.transient_retry_bounded_and_promotes \
    Kiseki.Protocols.TopologyDrainAndMerge.stepMigration_preserves_rf_floor \
    Kiseki.Protocols.TopologyDrainAndMerge.eviction_implies_all_shards_replaced_and_at_rf \
    Kiseki.Protocols.TopologyDrainAndMerge.split_range_exact_partition \
    Kiseki.Protocols.TopologyDrainAndMerge.mergeDeltasByHlc_preserves_sorted \
    Kiseki.Protocols.TopologyDrainAndMerge.inline_redb_gc_preserves_all_live_deltas \
    Kiseki.Protocols.TopologyDrainAndMerge.topology_event_or_lag_always_evicts_affected_layout \
    Kiseki.Protocols.all_protocols_verified \
    | "${LEAN_BIN_DIR}/nanoda_bin" "${PROTO_BUILD_DIR}/nanoda_config.json" >/dev/null
  echo "      Independent nanoda_bin kernel replay passed."
fi

echo "Formal verification suite passed."
