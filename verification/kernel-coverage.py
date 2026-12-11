#!/usr/bin/env python3
"""Gate: every Anneal-verified kernel function must be reachable from
production code.

An Anneal receipt proves a theorem about a function body. It says nothing
about whether anything *calls* that body. A kernel function with no caller is
a proof that protects code the shipped system never executes -- the proof is
valid, the guarantee is empty.

Two depths are measured, because the first is not enough:

  depth 1  the kernel function is referenced from somewhere in workspace
           `crates/*/src/` outside its own defining file.

  depth 2  at least one of those referencing functions ("wrappers") is ITSELF
           referenced from somewhere other than its own definition.

Depth 1 alone is misleading. A 2026-12-11 boundary audit found seven rules
that pass depth 1 while their only wrapper has zero callers -- the rule is
"reachable" from a function nothing invokes, so the shipped system still does
not enforce it. Four of those were shipping blockers (device removal with
live chunks, retention holds not blocking GC, audit not gating delta GC,
learner promotion without catch-up). Depth-2 failures are therefore reported
separately and prominently rather than folded into the orphan count.

Reference detection requires call shape (`name(`) or an import
(`use ...::name`), with `//` comments and `#[doc]`/`//!` lines stripped first.
A bare word match would count a mention in a doc comment as a caller.

Caveat, stated rather than hidden: this is a regex approximation of a call
graph, not a compiler-accurate one. Enclosing-function attribution picks the
nearest preceding `fn` in the same file. Dynamic dispatch through traits is
resolved by name, so a trait method implemented in many places collapses to
one node. Treat depth-2 output as a strong signal to inspect, not as proof.

Usage:
    kernel-coverage.py                 # gate (exit 1 on NEW depth-1 orphans)
    kernel-coverage.py --update-allow  # regenerate the depth-1 allowlist
    kernel-coverage.py --report        # full depth-1 + depth-2 breakdown

Exit codes:
    0  no new depth-1 orphan, no stale allowlist entry
    1  a new depth-1 orphan appeared, or an allowlist entry went stale
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
ALLOW = Path(__file__).resolve().parent / "kernel-coverage-allow.txt"

PUB_FN = re.compile(
    r'^\s*pub\s+(?:(?:const|unsafe|safe|extern\s+"[^"]*")\s+)*fn\s+([a-z_][a-z_0-9]*)',
    re.MULTILINE,
)
ANY_FN = re.compile(
    r'^\s*(?:pub\s+)?(?:(?:const|unsafe|safe|async|extern\s+"[^"]*")\s+)*fn\s+([a-z_][a-z_0-9]*)'
)


def strip_comments(line: str) -> str:
    """Drop line comments and doc comments so prose never counts as a call."""
    s = line.lstrip()
    if s.startswith(("//", "#!", "#[")):
        return ""
    return line.split("//", 1)[0]


def src_files() -> list[Path]:
    return sorted(p for p in REPO.glob("crates/*/src/**/*.rs") if p.is_file())


def kernel_files() -> list[Path]:
    return sorted(REPO.glob("crates/*/src/*_kernel.rs"))


def build_index(files: list[Path]) -> dict:
    """Map each file to its (line_no, text, enclosing_fn) triples."""
    index = {}
    for p in files:
        rows = []
        current = None
        for i, raw in enumerate(p.read_text(errors="replace").splitlines(), 1):
            m = ANY_FN.match(raw)
            if m:
                current = m.group(1)
            rows.append((i, strip_comments(raw), current))
        index[p] = rows
    return index


def referencing_fns(name: str, index: dict, exclude: Path) -> set:
    """Functions (as 'relpath::fn') that call or import `name`."""
    call = re.compile(rf"\b{re.escape(name)}\s*\(")
    use = re.compile(rf"\buse\b.*\b{re.escape(name)}\b")
    out = set()
    for p, rows in index.items():
        if p == exclude:
            continue
        rel = p.relative_to(REPO).as_posix()
        for lineno, text, encl in rows:
            if not text:
                continue
            if call.search(text) or use.search(text):
                out.add(f"{rel}::{encl or '<module>'}")
    return out


def main() -> int:
    args = sys.argv[1:]
    update = "--update-allow" in args
    report = "--report" in args

    kfiles = kernel_files()
    if not kfiles:
        raise SystemExit("error: no *_kernel.rs files found -- wrong repo root?")
    index = build_index(src_files())

    total = 0
    orphans: list[str] = []
    dead_wrapper: list[tuple[str, list[str]]] = []

    for path in kfiles:
        stem = path.stem
        for fn in PUB_FN.findall(path.read_text(errors="replace")):
            total += 1
            wrappers = referencing_fns(fn, index, exclude=path)
            if not wrappers:
                orphans.append(f"{stem}::{fn}")
                continue
            # depth 2: is any wrapper itself reached from elsewhere?
            live = []
            for w in sorted(wrappers):
                wfn = w.rsplit("::", 1)[1]
                if wfn == "<module>":
                    live.append(w)  # module-level use/const: treat as live
                    continue
                wpath = REPO / w.rsplit("::", 1)[0]
                if referencing_fns(wfn, index, exclude=wpath):
                    live.append(w)
            if not live:
                dead_wrapper.append((f"{stem}::{fn}", sorted(wrappers)))

    allow = set()
    if ALLOW.is_file():
        allow = {
            ln.strip()
            for ln in ALLOW.read_text().splitlines()
            if ln.strip() and not ln.lstrip().startswith("#")
        }

    if update:
        ALLOW.write_text(
            "\n".join(
                [
                    "# Anneal-verified kernel functions with no production caller",
                    "# (depth 1: no call or import anywhere in crates/*/src outside",
                    "# the kernel's own file).",
                    "#",
                    "# Each line is a proof that currently protects unreachable code.",
                    "# Wire the function into its production call path and delete the",
                    "# line, or drop the function and its spec. Regenerate with:",
                    "#     python3 verification/kernel-coverage.py --update-allow",
                    "#",
                    "# NOTE: passing depth 1 is not sufficient. Run --report to list",
                    "# rules reachable ONLY through a wrapper that nothing calls.",
                    "#",
                    f"# {len(orphans)} entries.",
                    "",
                ]
                + sorted(set(orphans))
                + [""]
            )
        )
        print(f"wrote {ALLOW.relative_to(REPO)} with {len(set(orphans))} entries")
        return 0

    reachable = total - len(orphans)
    print(
        f"kernel coverage: {reachable}/{total} verified kernel fns referenced "
        f"from production ({len(orphans)} orphaned, {len(allow)} allowlisted); "
        f"{len(dead_wrapper)} reachable ONLY via a wrapper nothing calls"
    )

    if dead_wrapper and report:
        print(
            "\ndepth-2 findings -- proven rule is referenced, but only from a "
            "function with no callers of its own:",
            file=sys.stderr,
        )
        for name, ws in sorted(dead_wrapper):
            print(f"  {name}", file=sys.stderr)
            for w in ws:
                print(f"      via {w}  (no callers)", file=sys.stderr)

    rc = 0
    new = sorted(set(orphans) - allow)
    stale = sorted(allow - set(orphans))
    if new:
        print(
            f"\nerror: {len(new)} NEW orphaned kernel function(s) -- verified "
            "but never called:",
            file=sys.stderr,
        )
        for e in new:
            print(f"  {e}", file=sys.stderr)
        print(
            "\nWire each into its production call path, or record it:\n"
            "    python3 verification/kernel-coverage.py --update-allow",
            file=sys.stderr,
        )
        rc = 1
    if stale:
        print(
            f"\nerror: {len(stale)} allowlist entry/entries no longer orphaned "
            "or no longer exist -- the allowlist must shrink, never drift:",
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
    if dead_wrapper and not report:
        print(
            f"\nnote: {len(dead_wrapper)} rule(s) pass depth 1 but are reachable "
            "only through a wrapper nothing calls. These are NOT gated (the "
            "call-graph approximation is too coarse to block on) but several "
            "such cases were shipping blockers in the 2026-12-11 audit. "
            "Run with --report to list them.",
            file=sys.stderr,
        )
    return rc


if __name__ == "__main__":
    sys.exit(main())
