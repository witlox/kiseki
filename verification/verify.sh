#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -n "${CARGO_ANNEAL:-}" ]]; then
  ANNEAL_BIN="${CARGO_ANNEAL}"
elif command -v cargo-anneal >/dev/null 2>&1; then
  ANNEAL_BIN="cargo-anneal"
else
  echo "error: cargo-anneal not found in PATH (or CARGO_ANNEAL env var)." >&2
  echo "Install via: cargo install --git https://github.com/google/anneal cargo-anneal && cargo anneal setup" >&2
  exit 2
fi

mkdir -p "${SCRIPT_DIR}/receipts"

exec "${ANNEAL_BIN}" anneal verify \
  --batch "${SCRIPT_DIR}/batch.json" \
  "$@"
