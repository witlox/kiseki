#!/usr/bin/env python3
"""Gate: ADRs must not cite implementation that does not exist.

ADRs name files, line numbers and symbols. Code moves; the references
rot, and a reader then cannot tell "this was never built" from "this
was renamed". Measured 2026-12-13 across 52 ADRs: 269 references, 8
misses — and half of those were renames, not absences, which is the
expensive kind of stale because it reads as unbuilt work.

Checks three things, conservatively (a false positive here costs more
than a miss, because it trains people to ignore the gate):

  1. every `crates|specs|docs|verification/...` path exists
  2. every `path:NNN` names a line the file actually has
  3. every `Type::method` / `fn_name()` symbol appears somewhere in the
     tracked Rust sources

MEASURED RESULT, 2026-12-13 — read this before trusting the baseline.
269 references across 52 ADRs yielded **one real defect**: ADR-048
pointed its slab-format row at `kiseki-chunk-cluster/src/slab.rs` when
the types shipped in `kiseki-chunk/src/slab.rs` (fixed). The ADRs'
implementation references are otherwise accurate, which is the opposite
of what was assumed going in.

The other six baselined entries are KNOWN-OK, in three false-positive
classes this parser cannot distinguish cheaply:

  1. a design sketch in a fenced block naming a file it proposes, e.g.
     ADR-049's `// crates/.../device_catalog.rs (new)`
  2. a planned artifact the ADR already labels, e.g. ADR-042's
     `docs/admin/native-gateway.md`, annotated "pending implementation"
  3. an EXTERNAL crate's API, e.g. ADR-035's `trigger_transfer_leader()`
     — real, in openraft 0.10.0-alpha.21 engine_impl.rs:572, but this
     parser only searches Kiseki's own sources

So the baseline is mostly correctly-labelled intent, not debt. The
gate's value is narrow and real: it fails on a NEW unresolvable
reference, which is how a rename starts reading as "never built".
Do not treat baseline size as a defect count.

Teaching the parser about fenced blocks, "(new)"/"pending" markers and
the cargo registry would cost more than the one defect it would have
found; revisit if the baseline starts growing.

Baseline is SHRINK-ONLY, mirroring verification/self-witnessing-*:
a new miss fails, and a baselined entry that is no longer a miss also
fails, so fixing one forces its removal. Entries are the genuinely
unbuilt or deliberately-aspirational references; a rename belongs in
the ADR as a correction, never in here.

Run: python3 verification/adr-impl-refs.py [--update-baseline]
"""
import re, sys, pathlib, subprocess

ROOT = pathlib.Path(__file__).resolve().parent.parent
ADR_DIR = ROOT / "specs/architecture/adr"
BASELINE = ROOT / "verification/adr-impl-refs-baseline.txt"

PATH_RE = re.compile(
    r'`?((?:crates|specs|docs|verification)/[\w./-]+\.(?:rs|py|toml|md|lean))(?::(\d+))?`?')
SYM_RE = re.compile(r'`([A-Z][A-Za-z0-9]+::[a-z_][a-z0-9_]*)`|`([a-z_][a-z0-9_]{3,})\(\)`')


def rust_sources() -> str:
    out = subprocess.run(
        ["bash", "-lc", "cd %s && cat $(git ls-files '*.rs')" % ROOT],
        capture_output=True, text=True)
    return out.stdout


def scan():
    tree = rust_sources()
    misses, checked = [], 0
    for adr in sorted(ADR_DIR.glob("*.md")):
        txt = adr.read_text(errors="ignore")
        for m in PATH_RE.finditer(txt):
            rel, line = m.group(1), m.group(2)
            checked += 1
            target = ROOT / rel
            if not target.exists():
                misses.append(f"{adr.name}\tpath\t{rel}")
            elif line:
                n = sum(1 for _ in target.open(errors="ignore"))
                if int(line) > n:
                    misses.append(f"{adr.name}\tline\t{rel}:{line} (file has {n})")
        for m in SYM_RE.finditer(txt):
            s = m.group(1) or m.group(2)
            checked += 1
            if s.split("::")[-1] not in tree:
                misses.append(f"{adr.name}\tsymbol\t{s}")
    return checked, sorted(set(misses))


def main() -> int:
    checked, misses = scan()
    if "--update-baseline" in sys.argv:
        BASELINE.write_text(
            "# ADR implementation references that do not resolve.\n"
            "# SHRINK-ONLY: a new entry fails the gate, and a stale entry\n"
            "# (no longer a miss) also fails — delete it when you fix the ADR.\n"
            "# A RENAME does not belong here: correct the ADR instead.\n"
            + "".join(f"{m}\n" for m in misses))
        print(f"adr-impl-refs: baseline written with {len(misses)} entry(ies)")
        return 0

    baseline = set()
    if BASELINE.exists():
        baseline = {l.rstrip("\n") for l in BASELINE.read_text().splitlines()
                    if l.strip() and not l.startswith("#")}
    now = set(misses)
    new, fixed = sorted(now - baseline), sorted(baseline - now)

    print(f"adr-impl-refs: {checked} reference(s) checked across "
          f"{len(list(ADR_DIR.glob('*.md')))} ADR(s); "
          f"{len(now)} unresolved, {len(baseline)} baselined")
    rc = 0
    if new:
        print("\nFAIL — ADR cites implementation that does not exist:")
        for m in new:
            print("  " + m.replace("\t", "  "))
        print("\nEither correct the reference (if the code moved — check for a\n"
              "rename before concluding it is absent), or mark the ADR text as\n"
              "unbuilt/aspirational and add the entry to the baseline.")
        rc = 1
    if fixed:
        print("\nFAIL — baseline is shrink-only; these no longer miss, delete them:")
        for m in fixed:
            print("  " + m.replace("\t", "  "))
        rc = 1
    if rc == 0:
        print("adr-impl-refs: OK")
    return rc


if __name__ == "__main__":
    sys.exit(main())
