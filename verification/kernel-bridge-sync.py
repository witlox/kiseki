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

The byte comparison is the fast pre-check that `make` runs. The binding
check is Lean's: `--emit-links DIR` writes one file per (bridge, unit)
pair that imports the unit's own `Spec` and the bridge module and states,
for every restated predicate,

    example : @Spec.<Name> = @<bridge namespace>.<Name> := rfl

`verification/verify.sh` compiles each unit's `Spec.lean` (the file Anneal
proves the Rust against in the same run) and then these files. So Lean,
not this script, decides that the predicate a bridge uses is the one the
kernel was proven to meet. It prints `<unit> <file>` per link file.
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


NS = re.compile(r"^namespace (\S+)\s*$")


def emit_links(out: pathlib.Path) -> int:
    out.mkdir(parents=True, exist_ok=True)
    groups: dict[tuple[str, str, str], list[str]] = {}
    for f in sorted((ROOT / "theorem").glob("*.lean")):
        lines = f.read_text().splitlines()
        ns = next((m.group(1) for line in lines if (m := NS.match(line))), None)
        for line in lines:
            m = MARK.match(line)
            if not m:
                continue
            if ns is None:
                print(f"kernel-bridge-sync: {f.name} has markers but no namespace", file=sys.stderr)
                return 1
            unit, name = m.groups()
            groups.setdefault((unit, f.stem, ns), []).append(name)
    if not groups:
        print("kernel-bridge-sync: no markers; nothing to link", file=sys.stderr)
        return 1
    for (unit, mod, ns), names in sorted(groups.items()):
        link = out / f"Link_{unit}__{mod}.lean"
        body = ["import Spec", f"import {mod}", ""]
        body += [f"example : @Spec.{n} = @{ns}.{n} := rfl" for n in names]
        link.write_text("\n".join(body) + "\n")
        print(f"{unit} {link}")
    return 0


def main() -> int:
    if len(sys.argv) == 3 and sys.argv[1] == "--emit-links":
        return emit_links(pathlib.Path(sys.argv[2]))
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
