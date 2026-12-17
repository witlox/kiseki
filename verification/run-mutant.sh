#!/usr/bin/env bash
# Phase 24 step 4: does a lemma's falsifying scenario actually fail when the
# lemma's enforcement is removed?
#
#   verification/run-mutant.sh <LEMMA-ID>
#
# Applies verification/mutants/<LEMMA-ID>.patch, rebuilds kiseki-server,
# runs exactly the BDD scenarios tagged `@lemma:<LEMMA-ID>`, and reverts.
#
#   exit 0  KILLED    at least one tagged scenario ran and failed
#   exit 1  SURVIVED  the tagged scenarios ran and passed: they cannot fail
#   exit 2  ERROR     no patch, a dirty target file, a build error, or no
#                     tagged scenario ran -- none of which says anything
#
# The revert and a clean rebuild run on every exit, so a mutant binary is
# never left in target/. Record a KILLED result in the lemma's row of
# specs/architecture/enforcement-map.md as `killed (YYYY-MM-DD)`.
set -euo pipefail
cd "$(dirname "$0")/.."

L=${1:?usage: verification/run-mutant.sh <lemma-id>}
P=verification/mutants/$L.patch
[ -f "$P" ] || { echo "run-mutant: no mutant $P"; exit 2; }

mapfile -t FILES < <(git apply --numstat "$P" | cut -f3)
if ! git diff --quiet -- "${FILES[@]}"; then
  echo "run-mutant: files the mutant touches have uncommitted edits; refusing: ${FILES[*]}"
  exit 2
fi

export TMPDIR=${TMPDIR:-$PWD/target/test-tmp}
export PATH="$HOME/.cargo/bin:$PATH"
mkdir -p "$TMPDIR" target/bdd-tmp
LOG=$TMPDIR/mutant-$L.log

restore() {
  git apply -R "$P"
  cargo build --locked -q -p kiseki-server >/dev/null 2>&1 \
    || echo "run-mutant: WARNING: rebuild after revert failed; target/debug/kiseki-server may be stale"
}
git apply "$P"
trap restore EXIT

if ! cargo build --locked -q -p kiseki-server >"$LOG" 2>&1; then
  echo "run-mutant: $L: ERROR (the mutant does not build; see $LOG)"
  exit 2
fi

set +e
TMPDIR=$PWD/target/bdd-tmp KISEKI_SERVER_BIN=$PWD/target/debug/kiseki-server \
  KISEKI_TAG_FILTER="lemma:$L" \
  cargo test --locked -p kiseki-acceptance --test acceptance >>"$LOG" 2>&1
set -e

SUMMARY=$(grep -E '^[0-9]+ scenarios? \(' "$LOG" | tail -1 || true)
if [ -z "$SUMMARY" ] || [[ "$SUMMARY" == 0\ scenario* ]]; then
  echo "run-mutant: $L: ERROR (no tagged scenario ran; see $LOG)"
  exit 2
fi
if [[ "$SUMMARY" =~ [0-9]+\ failed ]]; then
  echo "run-mutant: $L: KILLED ($SUMMARY)"
  exit 0
fi
echo "run-mutant: $L: SURVIVED ($SUMMARY) -- the tagged scenarios cannot fail"
exit 1
