#!/usr/bin/env python3
"""Phase 24 step 2: a kernel => lemma bridge restates an Anneal unit's
predicates, because the theorem modules cannot import a unit's Spec.lean
(Anneal builds it in its own module environment). A restated predicate that
drifts from its source would make the bridge prove a fact about a kernel
that does not exist, so this gate compares them byte for byte.

Each restated definition in verification/theorem/*.lean is preceded by

    -- kernel-bridge-sync: <unit> <Name>

and the definition (from `def <Name>` up to the next blank line) must equal,
after stripping trailing whitespace, the definition of the same name in
verification/<unit>/Spec.lean. A marker whose unit, file or definition
cannot be found fails; it does not pass.
"""
from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent
MARK = re.compile(r"^-- kernel-bridge-sync: (\S+) (\S+)\s*$")


def block(lines: list[str], start: int) -> str:
    out = []
    for line in lines[start:]:
        if not line.strip():
            break
        out.append(line.rstrip())
    return "\n".join(out)


def find_def(text: str, name: str) -> str | None:
    lines = text.splitlines()
    pat = re.compile(rf"^def {re.escape(name)}\b")
    hits = [i for i, l in enumerate(lines) if pat.match(l)]
    if len(hits) != 1:
        return None
    return block(lines, hits[0])


def main() -> int:
    errors: list[str] = []
    checked = 0
    for f in sorted((ROOT / "theorem").glob("*.lean")):
        lines = f.read_text().splitlines()
        for i, line in enumerate(lines):
            m = MARK.match(line)
            if not m:
                continue
            unit, name = m.groups()
            where = f"{f.name}:{i + 1}"
            spec = ROOT / unit / "Spec.lean"
            if not spec.is_file():
                errors.append(f"{where}: no unit spec {spec.relative_to(ROOT.parent)}")
                continue
            src = find_def(spec.read_text(), name)
            if src is None:
                errors.append(f"{where}: `def {name}` not found exactly once in {unit}/Spec.lean")
                continue
            if i + 1 >= len(lines) or not lines[i + 1].startswith(f"def {name}"):
                errors.append(f"{where}: the marker is not followed by `def {name}`")
                continue
            copy = block(lines, i + 1)
            if copy != src:
                errors.append(f"{where}: `{name}` differs from {unit}/Spec.lean")
                continue
            checked += 1
    if errors:
        print("kernel-bridge-sync: FAIL")
        for e in errors:
            print("  - " + e)
        return 1
    print(f"kernel-bridge-sync: OK — {checked} restated kernel predicates match their unit specs")
    return 0


if __name__ == "__main__":
    sys.exit(main())
