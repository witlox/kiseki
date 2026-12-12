#!/usr/bin/env python3
"""Gate: every Anneal unit's Rust source still matches what its receipt
attests, and still compiles the way Anneal compiles it.

Why this exists
---------------
An Anneal in-place unit compiles its target as a *standalone* crate: one
`crate_root`, the `source_files` the request lists, and **no external
crates linked**. Two things therefore break a unit without touching a
single proof file:

1.  Editing the target `.rs` makes the receipt's recorded `sources[].sha256`
    stale, so `verify.sh` rejects it.
2.  Adding a path to another crate (`kiseki_common::...`) makes the
    standalone compilation fail with E0433, even though the normal
    `cargo build` is perfectly happy.

Commit 63a462f hit both at once -- it replaced a duplicated rule body in
`kiseki-log/src/shard_inline_threshold.rs` with a call to the canonical
kernel in `kiseki-common`, which is the right thing for enforcement and
fatal for that file's proof unit. It took a 10-minute CI job to surface.
This check finds the same thing in seconds, with no Lean toolchain and no
cargo-anneal, so it belongs in `make verify` rather than `make verify-lean`.

It deliberately does NOT replay any proof. It answers only: "is the code
under the proof still the code the proof was taken against, and can it
still be built in the proof's own compilation mode?"
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent
RECEIPTS = ROOT / "receipts"


def main() -> int:
    requests = sorted(ROOT.glob("*/request.json"))
    if not requests:
        print("no Anneal unit requests found", file=sys.stderr)
        return 1

    stale: list[tuple[str, str]] = []
    broken: list[tuple[str, str]] = []
    missing: list[tuple[str, str]] = []

    with tempfile.TemporaryDirectory() as tmp:
        tmpdir = pathlib.Path(tmp)
        for req_path in requests:
            unit = req_path.parent.name
            req = json.loads(req_path.read_text())
            comp = req.get("compilation", {})
            src_root = (req_path.parent / comp.get("source_root", ".")).resolve()
            crate_root = src_root / comp.get("crate_root", "")

            if not crate_root.is_file():
                missing.append((unit, f"crate_root not found: {crate_root}"))
                continue

            # 1. Does it still compile the way Anneal compiles it?
            proc = subprocess.run(
                [
                    "rustc",
                    "--edition",
                    str(comp.get("edition", "2021")),
                    "--crate-name",
                    str(comp.get("crate_name", unit)).replace("-", "_"),
                    "--crate-type",
                    "lib",
                    "--emit=metadata",
                    "-o",
                    str(tmpdir / f"{unit}.rmeta"),
                    str(crate_root),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                first = next(
                    (ln for ln in proc.stderr.splitlines() if ln.startswith("error")),
                    proc.stderr.strip().splitlines()[0] if proc.stderr.strip() else "unknown",
                )
                broken.append((unit, first.strip()))

            # 2. Does the source still match what the receipt attests?
            receipt = RECEIPTS / f"{unit}.receipt.json"
            if not receipt.is_file():
                missing.append((unit, "receipt not found"))
                continue
            entries = json.loads(receipt.read_text()).get("sources", [])
            if not entries:
                missing.append((unit, "receipt lists no sources to check"))
            for entry in entries:
                # `relative_path` is the field cargo-anneal writes. Fall back
                # to `path` in case the schema is ever widened -- but if
                # NEITHER is present, say so loudly instead of skipping.
                # A check that silently inspects nothing is worse than no
                # check: the first draft of this script read `path`, found it
                # absent, and reported every unit clean while verifying no
                # digest at all.
                raw = entry.get("relative_path") or entry.get("path") or ""
                name = pathlib.Path(raw).name
                if not name:
                    missing.append((unit, f"source entry has no path field: {entry!r}"))
                    continue
                if not name.endswith(".rs"):
                    continue
                target = src_root / name
                if not target.is_file():
                    missing.append((unit, f"attested source missing: {name}"))
                    continue
                actual = hashlib.sha256(target.read_bytes()).hexdigest()
                if actual != entry.get("sha256", ""):
                    stale.append((unit, name))

    for unit, detail in broken:
        print(f"BROKEN  {unit}: does not compile standalone -- {detail}")
    for unit, name in stale:
        print(f"STALE   {unit}: {name} changed since the receipt was taken")
    for unit, detail in missing:
        print(f"MISSING {unit}: {detail}")

    if broken or stale or missing:
        print()
        if broken:
            print(
                "A unit that does not compile standalone usually means a path to "
                "another crate was added to a verified file. Move the cross-crate "
                "call to the caller instead -- the verified file must stay "
                "self-contained."
            )
        if stale:
            print(
                "A stale source needs `make verify-lean` to regenerate that "
                "unit's receipt (Phase 19 work: it replays the Lean proof)."
            )
        print(
            f"\nunit source integrity: {len(requests) - len(broken) - len(stale) - len(missing)}"
            f"/{len(requests)} units clean"
        )
        return 1

    print(f"unit source integrity: {len(requests)}/{len(requests)} units clean "
          f"(compile standalone, sources match their receipts)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
