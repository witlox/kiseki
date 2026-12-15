#!/usr/bin/env python3
"""Gate: every line of specs/theorem.md §4 is stated in Lean, and nothing else is.

Each logical line of a §4 code block (a line plus its indented continuation
lines, whitespace collapsed) must appear verbatim in exactly one comment of
the form

    -- spec: <line>            the definition below states it
    -- spec-deferred: <line>   stated in a later phase

in verification/theorem/*.lean. A comment whose text matches no §4 line
fails too, so editing the spec without editing the Lean — or the reverse —
cannot pass.

--final additionally rejects spec-deferred lines: the end state is that every
line is stated.

A line this gate cannot find is reported, not skipped. A gate that cannot
parse its input must not report success (see CLAUDE.md, the I-FUSE-n regex
gap).
"""

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
THEOREM = ROOT / "specs" / "theorem.md"
LEAN_DIR = ROOT / "verification" / "theorem"
TAG = re.compile(r"^\s*--\s*(spec|spec-deferred):\s*(.*?)\s*$")


def norm(s: str) -> str:
    return " ".join(s.split())


def spec_lines() -> list[tuple[str, str]]:
    text = THEOREM.read_text()
    start = text.find("\n## 4. Clauses")
    end = text.find("\n## 5.", start)
    if start < 0 or end < 0:
        sys.exit("theorem-sync: cannot locate §4 in specs/theorem.md")
    out: list[tuple[str, str]] = []
    clause = None
    in_code = False
    for raw in text[start:end].splitlines():
        m = re.match(r"^### \((\w)\)", raw)
        if m and not in_code:
            clause = m.group(1)
            continue
        if raw.startswith("```"):
            in_code = not in_code
            continue
        if not in_code or not raw.strip():
            continue
        if raw[0].isspace() and out:
            out[-1] = (out[-1][0], out[-1][1] + " " + raw.strip())
        else:
            out.append((clause or "?", raw.strip()))
    return [(c, norm(line)) for c, line in out]


def lean_tags() -> list[tuple[str, str, str]]:
    tags = []
    for f in sorted(LEAN_DIR.glob("*.lean")):
        for n, raw in enumerate(f.read_text().splitlines(), 1):
            m = TAG.match(raw)
            if m:
                tags.append((m.group(1), norm(m.group(2)), f"{f.name}:{n}"))
    return tags


def main() -> int:
    final = "--final" in sys.argv[1:]
    lines = spec_lines()
    tags = lean_tags()
    if not lines:
        print("theorem-sync: FAIL — found no §4 code-block lines")
        return 1
    problems = []
    by_text: dict[str, list[tuple[str, str]]] = {}
    for kind, text, where in tags:
        by_text.setdefault(text, []).append((kind, where))
    spec_set = {t for _, t in lines}
    stated = deferred = 0
    for clause, text in lines:
        hits = by_text.get(text, [])
        if not hits:
            problems.append(f"({clause}) not stated in Lean: {text}")
        elif len(hits) > 1:
            problems.append(f"({clause}) tagged {len(hits)} times: {[w for _, w in hits]}")
        elif hits[0][0] == "spec-deferred":
            deferred += 1
            if final:
                problems.append(f"({clause}) still deferred at {hits[0][1]}: {text}")
        else:
            stated += 1
    for kind, text, where in tags:
        if text not in spec_set:
            problems.append(f"{where}: {kind} tag matches no §4 line: {text}")
    for p in problems:
        print("theorem-sync: FAIL —", p)
    if problems:
        return 1
    print(
        f"theorem-sync: OK — {len(lines)} §4 lines: {stated} stated in Lean, "
        f"{deferred} deferred{' (rejected under --final)' if final else ''}."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
