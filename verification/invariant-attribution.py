#!/usr/bin/env python3
"""Gate: every invariant ID a unit CLAIMS to verify must actually appear in
that unit's `Spec.lean` or in its target production `.rs`.

`verification/README.md` is the human-readable index of what the 24 Anneal
units prove. A 2026-12-11 audit found at least 24 claimed invariant IDs that
appear in neither place -- the worst case asserting `I-NG1..I-NG17` for a
kernel that covers the non-contiguous set
`{NG6c, 9, 11, 12, 14, 18, 19, 22, 24, 26, 28}`, wrong in both directions.
Because `CLAUDE.md`'s "covering all 19 invariant families" is computed from
these claims, a wrong claim inflates the apparent coverage of the whole suite.

This is a *documentation* gate, not a proof gate. It cannot tell you that a
spec is adequate -- only that the README is not claiming ground the unit never
touches. Passing it means the index is honest about its scope.

The 2026-12-12 baseline is 54 unsupported claims across 15 of the 24 units,
recorded in `invariant-attribution-allow.txt`. The allowlist is SHRINK-ONLY:
a new bad claim fails, and so does an allowlist entry that is no longer bad.
Working the baseline down is Phase 22a of
`specs/implementation/enforcement-parity.md`. Two distinct repairs are needed
per entry and they must not be confused:

  * the unit genuinely does not cover that invariant -> narrow the README row
  * the unit covers it but the kernel rustdoc omits the ID -> add the ID, which
    changes a `*_kernel.rs` byte and therefore forces a receipt regeneration;
    batch those into Phase 19c rather than paying the Lean round-trip per claim

Usage:
    invariant-attribution.py                # gate against the allowlist
    invariant-attribution.py --report       # also list every verified claim
    invariant-attribution.py --update-allow # re-baseline (must only shrink)

Exit codes:
    0  no new unsupported claim, no stale allowlist entry
    1  a new unsupported claim appeared, or an allowlist entry went stale
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
README = Path(__file__).resolve().parent / "README.md"
ALLOW = Path(__file__).resolve().parent / "invariant-attribution-allow.txt"

ALLOW_HEADER = [
    "# Invariant IDs that `verification/README.md` claims a unit verifies, but",
    "# which appear in NEITHER that unit's Spec.lean NOR its target .rs.",
    "#",
    "# Each line is an over-claim in the index of what the proof suite covers.",
    "# `CLAUDE.md`'s \"covering all 19 invariant families\" figure is computed",
    "# from these rows, so an over-claim inflates the apparent reach of the",
    "# whole suite. The 2026-12-11 audit put the count at 'at least 24'; the",
    "# mechanical check finds 54.",
    "#",
    "# SHRINK-ONLY: a new bad claim fails the gate, and so does an entry here",
    "# that is no longer bad. Regenerate with:",
    "#     python3 verification/invariant-attribution.py --update-allow",
    "#",
    "# Two different repairs, do not confuse them:",
    "#   * the unit does not cover it      -> narrow the README row",
    "#   * the kernel rustdoc omits the ID -> adding it changes a kernel byte",
    "#     and forces a receipt regen; batch into Phase 19c",
    "#",
]

ROW = re.compile(r"^\|\s*(\d+)\s*\|(.+)$")
BACKTICKED = re.compile(r"`([^`]+)`")
# `I-NG6c`, `I-L4`, `I-CP-Move`
# Third alternative (`-[0-9]{1,2}(\.[0-9])?`) added 2026-12-13. Without it
# the `I-FUSE-n` family matched NEITHER of the first two — `FUSE` consumed
# the name, then alt 1 wanted a digit (next char is `-`) and alt 2 wanted
# `-[A-Za-z]+` (next is `-1`). All 8 of unit 24's claims were therefore
# invisible to this gate: neither `ok` nor `BAD`, so the gate attested 18
# of 19 invariant families while reporting a clean sweep. The `\.[0-9]`
# tail is for `I-FUSE-3.1`. Cross-check: under the old pattern
# specs/invariants.md yielded 177 distinct ids, under this one 185 — the
# documented total.
INV = re.compile(r"\bI-[A-Za-z]{1,4}(?:[0-9]{1,2}[a-z]?|-[A-Za-z]+|-[0-9]{1,2}(?:\.[0-9])?)\b")
# `I-N1`..`I-N7` / `I-N1`-`I-N7` / I-N1..I-N7
# The `-?` in the family capture is load-bearing (added 2026-12-13). Without
# it, `I-FUSE-1`..`I-FUSE-4` did not match at all: `[A-Za-z]{1,4}` consumed
# `FUSE` and the next char was `-`, not a digit. The row's range therefore
# contributed only the two endpoints that INV found literally, so I-FUSE-2
# and I-FUSE-3 were CLAIMED BUT NEVER CHECKED — a range silently narrowing to
# its endpoints is worse than one that fails loudly. With `-?`, the family is
# captured as `FUSE-` and `f"I-{fam}{n}"` rebuilds `I-FUSE-2` correctly.
RANGE = re.compile(
    r"`?(I-([A-Za-z]{1,4}-?))([0-9]{1,2})`?\s*(?:\.\.|-{1,2}|–|through)\s*`?I-\2([0-9]{1,2})`?"
)


def expand_ranges(cell: str) -> tuple[set[str], set[str]]:
    """Return (ids, explicit_range_ids). Ranges are expanded inclusively."""
    ranged: set[str] = set()
    for m in RANGE.finditer(cell):
        fam, lo, hi = m.group(2), int(m.group(3)), int(m.group(4))
        if lo <= hi and hi - lo <= 40:
            ranged |= {f"I-{fam}{n}" for n in range(lo, hi + 1)}
    ids = set(INV.findall(cell)) | ranged
    return ids, ranged


def main() -> int:
    report = "--report" in sys.argv
    if not README.is_file():
        raise SystemExit(f"error: {README} not found -- wrong repo root?")

    bad: list[tuple[str, str, str]] = []
    ok: list[tuple[str, str]] = []
    rows = 0
    unparseable: list[str] = []

    for raw in README.read_text(errors="replace").splitlines():
        m = ROW.match(raw)
        if not m:
            continue
        cells = [c.strip() for c in m.group(2).split("|")]
        # Two table shapes live in README.md, and `ROW` has already consumed
        # the leading `| <n> |` cell, so the counts below exclude it:
        #
        #   6 cells -- Anneal MIR unit table:
        #       unit | profile | target .rs | claims | (trailing empty)
        #   4 cells -- Lean protocol module table:
        #       module.lean | claims | theorems | (trailing empty)
        #
        # Until 2026-12-14 this read `cells[3]` unconditionally. That is the
        # claims column for a 6-cell row, but for a 4-cell protocol row it is
        # the TRAILING EMPTY cell -- so every protocol module contributed
        # exactly zero claims while still counting as a scanned row, and the
        # sweep reported "0 unsupported" because it had nothing to check.
        # A row whose claims cannot be located is not a row that passed.
        if len(cells) >= 6:
            unit_cell, target_cell, claim_cell = cells[0], cells[2], cells[3]
        elif len(cells) == 4:
            # Protocol modules have no target Rust at all; the module is its
            # own authority (see the haystack construction below).
            unit_cell, target_cell, claim_cell = cells[0], "", cells[1]
        else:
            unparseable.append(raw[:80])
            continue

        unit_m = BACKTICKED.search(unit_cell)
        if not unit_m:
            unparseable.append(raw[:80])
            continue
        unit = unit_m.group(1).rstrip("/")
        rows += 1

        haystack = ""
        # Anneal MIR units are directories holding Spec.lean; the mechanized
        # protocol modules are single `protocols/*.lean` files with no target
        # Rust at all, so the module itself is the authority for its claims.
        unit_path = REPO / "verification" / unit
        if unit_path.is_file() and unit_path.suffix == ".lean":
            haystack += unit_path.read_text(errors="replace")
        spec = unit_path / "Spec.lean"
        if spec.is_file():
            haystack += spec.read_text(errors="replace")
        for cand in BACKTICKED.findall(target_cell):
            tp = REPO / cand
            if tp.is_file() and tp.suffix == ".rs":
                haystack += tp.read_text(errors="replace")

        if not haystack:
            bad.append((unit, "<no Spec.lean or target .rs resolved>", ""))
            continue

        ids, _ = expand_ranges(claim_cell)
        for inv in sorted(ids):
            if re.search(rf"\b{re.escape(inv)}\b", haystack):
                ok.append((unit, inv))
            else:
                bad.append((unit, inv, claim_cell[:60]))

    found = {f"{unit} {inv}" for unit, inv, _ in bad}
    allow: set[str] = set()
    if ALLOW.is_file():
        allow = {
            ln.split("#", 1)[0].strip()
            for ln in ALLOW.read_text().splitlines()
            if ln.strip() and not ln.lstrip().startswith("#")
        }
        allow.discard("")

    if "--update-allow" in sys.argv:
        ALLOW.write_text(
            "\n".join(ALLOW_HEADER + [f"# {len(found)} entries.", ""] + sorted(found) + [""])
        )
        print(f"wrote {ALLOW.relative_to(REPO)} with {len(found)} entries")
        return 0

    print(
        f"invariant attribution: {len(ok)} claim(s) supported across {rows} unit "
        f"row(s); {len(found)} unsupported ({len(allow)} allowlisted)"
    )
    if report:
        for unit, inv in ok:
            print(f"  ok  {unit:<42} {inv}", file=sys.stderr)
        for e in sorted(found):
            print(f"  BAD {e}", file=sys.stderr)

    rc = 0
    if unparseable:
        print(
            f"\nerror: {len(unparseable)} table row(s) could not be parsed:",
            file=sys.stderr,
        )
        for s in unparseable:
            print(f"  {s}", file=sys.stderr)
        rc = 1
    new = sorted(found - allow)
    stale = sorted(allow - found)
    if new:
        print(
            f"\nerror: {len(new)} NEW invariant claim(s) appear in NEITHER the "
            "unit's Spec.lean NOR its target .rs:",
            file=sys.stderr,
        )
        for e in new:
            print(f"  {e}", file=sys.stderr)
        print(
            "\nEither the unit does not cover that invariant (narrow the README\n"
            "row), or the ID is missing from the spec/kernel that does cover it.\n"
            "Do NOT widen a claim to silence this -- `CLAUDE.md`'s family-coverage\n"
            "figure is computed from these rows.",
            file=sys.stderr,
        )
        rc = 1
    if stale:
        print(
            f"\nerror: {len(stale)} allowlist entry/entries are no longer "
            "unsupported -- the allowlist must shrink, never drift:",
            file=sys.stderr,
        )
        for e in stale:
            print(f"  {e}", file=sys.stderr)
        print(
            "\nRefresh with:\n"
            "    python3 verification/invariant-attribution.py --update-allow",
            file=sys.stderr,
        )
        rc = 1
    return rc


def claimed_ids() -> set[str]:
    """IDs claimed in a README row's claims cell -- the claims `main()` gates.
    Same two table shapes as `main()`."""
    out: set[str] = set()
    for raw in README.read_text(errors="replace").splitlines():
        m = ROW.match(raw)
        if not m:
            continue
        cells = [c.strip() for c in m.group(2).split("|")]
        if len(cells) >= 6:
            out |= expand_ranges(cells[3])[0]
        elif len(cells) == 4:
            out |= expand_ranges(cells[1])[0]
    return out


def coverage() -> int:
    """Print the per-invariant attribution figure: how many catalogue IDs some
    `.lean` file under `verification/` names.

    `verification/theorem/` is excluded by rule (Phase 23b): its lemma files
    name an ID as a *hypothesis* of a clause proof, which assumes the
    invariant rather than proving it. Counting those would let the figure
    rise by writing the assumption down."""
    root = REPO
    ids = [m.group(1) for line in (root / "specs" / "invariants.md").read_text().splitlines()
           for m in [re.match(r"^\| *(I-[A-Za-z0-9.-]+) *\|", line)] if m]
    theorem_dir = root / "verification" / "theorem"
    text = "\n".join(
        f.read_text(errors="ignore")
        for f in (root / "verification").rglob("*.lean")
        if theorem_dir not in f.parents and ".lake" not in f.parts)
    named = [i for i in ids
             if re.search(r"(?<![A-Za-z0-9-])" + re.escape(i) + r"(?![0-9A-Za-z]|\.[0-9])", text)]
    print(f"invariant coverage: {len(named)} of {len(ids)} invariants are named by some "
          f".lean file outside verification/theorem/ (attribution, not proof depth)")
    # The naming figure counts docstring mentions too: a module keeps naming an
    # ID after a bridge review drops its claim (Phase 23b). The claimed figure
    # counts only IDs in a README claims cell, each checked by `main()`.
    claimed = [i for i in ids if i in claimed_ids()]
    print(f"invariant claims: {len(claimed)} of {len(ids)} invariants are claimed by a "
          f"README row that the attribution gate checks")
    if "--report" in sys.argv:
        for i in ids:
            if i not in named:
                print(f"  not named: {i}")
        for i in ids:
            if i in named and i not in claimed:
                print(f"  named, not claimed: {i}")
    return 0


if __name__ == "__main__":
    sys.exit(coverage() if "--coverage" in sys.argv else main())
