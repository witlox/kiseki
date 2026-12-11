#!/usr/bin/env python3
"""Gate: every Anneal-verified kernel function must be reachable from
production code.

An Anneal receipt proves a theorem about a function body. It says nothing
about whether anything *calls* that body. A kernel function with no caller
is a proof that protects code the shipped system never executes -- the
proof is valid, the guarantee is empty.

This gate enumerates `pub fn` items in `crates/**/src/*_kernel.rs` and
requires each to be referenced at least once from workspace `src/` outside
its own defining file. Functions that are not yet wired are tracked
explicitly in `kernel-coverage-allow.txt` so the gate fails on *new*
orphans while the existing backlog is burned down.

Usage:
    kernel-coverage.py [--update-allow]

Exit codes:
    0  every kernel function is either wired or explicitly allowlisted
    1  a new orphan appeared, or an allowlist entry became stale/obsolete
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
ALLOW = Path(__file__).resolve().parent / "kernel-coverage-allow.txt"

# `pub fn`, `pub const fn`, `pub unsafe fn`, `pub extern "C" fn`, ...
PUB_FN = re.compile(
    r'^\s*pub\s+(?:(?:const|unsafe|safe|extern\s+"[^"]*")\s+)*fn\s+([a-z_][a-z_0-9]*)',
    re.MULTILINE,
)


def kernel_files() -> list[Path]:
    return sorted(REPO.glob("crates/*/src/*_kernel.rs"))


def load_allow() -> tuple[set[str], list[str]]:
    """Return (entries, raw_lines). Blank lines and `#` comments ignored."""
    if not ALLOW.is_file():
        return set(), []
    raw = ALLOW.read_text().splitlines()
    entries = {
        ln.strip() for ln in raw if ln.strip() and not ln.lstrip().startswith("#")
    }
    return entries, raw


def references(fn: str, exclude: Path) -> int:
    """Count references to `fn` in workspace src/, excluding its own file.

    Uses `git grep -w` so the search honours the index rather than picking
    up build artifacts, and so it is fast on a large tree.
    """
    proc = subprocess.run(
        ["git", "grep", "-nw", fn],
        cwd=REPO,
        capture_output=True,
        text=True,
    )
    # rc 1 == no matches, which is a legitimate result, not an error.
    if proc.returncode not in (0, 1):
        raise SystemExit(f"error: git grep failed for {fn!r}: {proc.stderr.strip()}")
    rel = exclude.relative_to(REPO).as_posix()
    hits = 0
    for ln in proc.stdout.splitlines():
        path = ln.split(":", 1)[0]
        if path == rel:
            continue  # the definition itself
        if not path.startswith("crates/") or "/src/" not in path:
            continue  # tests, specs, docs do not count as production callers
        hits += 1
    return hits


def main() -> int:
    update = "--update-allow" in sys.argv[1:]

    files = kernel_files()
    if not files:
        raise SystemExit("error: no *_kernel.rs files found -- wrong repo root?")

    total = 0
    orphans: list[str] = []
    for path in files:
        stem = path.stem
        for fn in PUB_FN.findall(path.read_text()):
            total += 1
            if references(fn, path) == 0:
                orphans.append(f"{stem}::{fn}")

    allow, _ = load_allow()
    orphan_set = set(orphans)

    if update:
        body = "\n".join(
            [
                "# Anneal-verified kernel functions with no production caller.",
                "#",
                "# Each line is a proof that currently protects unreachable code.",
                "# Wire the function into its production call path and delete the",
                "# line, or drop the function and its spec. Regenerate with:",
                "#     python3 verification/kernel-coverage.py --update-allow",
                "#",
                f"# {len(orphans)} entries.",
                "",
            ]
            + sorted(orphan_set)
            + [""]
        )
        ALLOW.write_text(body)
        print(f"wrote {ALLOW.relative_to(REPO)} with {len(orphan_set)} entries")
        return 0

    new = sorted(orphan_set - allow)
    stale = sorted(allow - orphan_set)

    wired = total - len(orphans)
    print(
        f"kernel coverage: {wired}/{total} verified kernel fns reachable from "
        f"production ({len(orphans)} orphaned, {len(allow)} allowlisted)"
    )

    rc = 0
    if new:
        print(
            f"\nerror: {len(new)} NEW orphaned kernel function(s) -- verified but "
            "never called:",
            file=sys.stderr,
        )
        for e in new:
            print(f"  {e}", file=sys.stderr)
        print(
            "\nWire each into its production call path, or if it is genuinely "
            "not needed yet, record it:\n"
            "    python3 verification/kernel-coverage.py --update-allow",
            file=sys.stderr,
        )
        rc = 1
    if stale:
        print(
            f"\nerror: {len(stale)} allowlist entry/entries no longer orphaned or "
            "no longer exist -- the allowlist must shrink, never drift:",
            file=sys.stderr,
        )
        for e in stale:
            print(f"  {e}", file=sys.stderr)
        print(
            "\nRefresh with:\n"
            "    python3 verification/kernel-coverage.py --update-allow",
            file=sys.stderr,
        )
        rc = 1
    return rc


if __name__ == "__main__":
    sys.exit(main())
