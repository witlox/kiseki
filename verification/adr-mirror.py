#!/usr/bin/env python3
"""Gate: `docs/decisions/adr/` must be a byte-exact copy of `specs/architecture/adr/`.

Why this exists
---------------
Both trees were hand-maintained, so drift was the default rather than an
anomaly: on 2026-12-13, 13 of 52 ADRs differed. Twelve were harmless --
`specs/` held a later rewrite and `docs/` the superseded text. One was not:
**ADR-008's accepted Rev 2 (2026-05-15, per-shard leader exposure) existed
ONLY in `docs/`**, while `specs/architecture/adr/008` was a 46-line stub
with no mention of it. An accepted architectural decision was reachable
only through the copy that `.claude/CLAUDE.md` calls the non-authoritative
one, and nothing reported that.

That is the failure this gate prevents, and note which direction it ran:
the risk is not only a stale mirror, it is **content that exists solely in
the mirror**. Converting `docs/` to a generated copy without checking first
would have deleted it.

`specs/` is ground truth ("Layer precedence"), so the sync is one-way:
specs -> docs. There is deliberately **no allowlist**. If the published
book needs different text, change the source; a per-file exemption is how
13 files drifted in the first place.

Fix a failure with `make docs-sync`, then re-run. Do NOT hand-edit
`docs/decisions/adr/` -- that is what this gate is for.
"""

import pathlib
import sys

SRC = pathlib.Path("specs/architecture/adr")
MIRROR = pathlib.Path("docs/decisions/adr")


def main() -> int:
    if not SRC.is_dir() or not MIRROR.is_dir():
        print(f"adr-mirror: missing directory ({SRC} or {MIRROR})", file=sys.stderr)
        return 1

    src = {p.name: p for p in SRC.glob("*.md")}
    mir = {p.name: p for p in MIRROR.glob("*.md")}

    missing = sorted(set(src) - set(mir))   # in specs, not published
    orphan = sorted(set(mir) - set(src))    # published, no source
    differs = sorted(
        n for n in (set(src) & set(mir))
        if src[n].read_bytes() != mir[n].read_bytes()
    )

    for n in missing:
        print(f"adr-mirror: BAD {n} -- in {SRC}, not published to {MIRROR}", file=sys.stderr)
    for n in orphan:
        print(
            f"adr-mirror: BAD {n} -- published in {MIRROR} with no source in {SRC}. "
            "Read it before deleting: content may exist only here (ADR-008 did).",
            file=sys.stderr,
        )
    for n in differs:
        print(f"adr-mirror: BAD {n} -- copies differ", file=sys.stderr)

    bad = len(missing) + len(orphan) + len(differs)
    print(f"adr-mirror: {len(src)} ADR(s) in {SRC}; {bad} mismatch(es)", file=sys.stderr)
    if bad:
        print(
            "adr-mirror: run `make docs-sync` (specs -> docs). If the mismatch is "
            "content that exists ONLY in docs/, merge it into specs/ FIRST or the "
            "sync destroys it.",
            file=sys.stderr,
        )
        return 1
    print("adr-mirror: OK", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
