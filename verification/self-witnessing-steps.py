#!/usr/bin/env python3
"""Report BDD `Then` steps that manufacture the evidence they check.

A `Then` is supposed to observe. When its body writes to world state and
then asserts on what it wrote, the assertion holds by construction: it
tests the test, and it passes whether or not any production path does the
thing the step is named for. `verification/unbound-steps.py` catches a step
no scenario can reach; this catches a step that runs, goes green, and
means nothing.

Two shapes are reported, both measured on the same `Then` bodies.

**self-witness** -- a path is written (`.push`, `.insert`, `.append`,
`.extend`) and that same path appears inside an `assert!` in the body. The
specimen, `kms.rs::then_shred_audit` before the 2026-12-12 sweep:

    w.control.audit_events.push("crypto_shred".into());
    assert!(!w.control.audit_events.is_empty());

Push a string, assert the vector is non-empty. It cannot fail.

**write-only** -- the body writes world state and contains no assertion at
all, so it is a write wearing a `Then`'s name. `log.rs::then_split_event`
was this: it appended an `AuditEvent` and returned.

A third shape is deliberately *not* reported, because it is legitimate: a
`Then` that records a value for a later step to consume and also asserts
something real of its own. `log.rs::then_new_shard` registers a shard name
in `w.shard_names` and then asserts the shard exists; the write is
bookkeeping, not evidence.

The sharpest variant this catches is laundering. `pnfs.rs::then_audit_emitted`
asserted honestly against the production security gate's result, then
appended the event into the world's audit log with a comment explaining the
append was "so downstream Thens can also assert presence" -- and the only
reader was an `assert!(!...query(...).is_empty())` three lines below it. Half
an honest step is still a self-witness.

**inert** -- a third shape, added 2026-12-13, measured only on `Then`s a
scenario can actually reach. The body never mentions the world at all, so
whatever it does, it is not observing the system. Two sub-cases, both
flagged: a body that is empty once comments are stripped, and a body that
builds local values and asserts on those. The first two shapes only look at
`Then`s that *write* world state, so neither sub-case was visible to them:
`chunk.rs::then_chunk_lost` has an empty body, and
`admin.rs::then_rebalance_stops` builds local values and asserts on those.
Reachability matters here in a way it does not for the other
shapes: an inert `Then` no scenario reaches is dead code, which
`unbound-steps.py` already owns, while an inert `Then` a scenario *does*
reach runs on every lane and reports green for nothing. The sharpest
specimen is `chunk.rs:862-874`: the three steps behind "a ChunkLost event
is emitted", "the Composition context is notified" and "the cluster admin
is alerted" all have empty bodies, so that scenario's entire data-loss
claim is decoration.

The first two shapes are a **hard zero** -- a step of either shape is never
the right way to express an assertion, so the fix is always available. The
inert shape carries a **shrink-only baseline**
(`self-witnessing-inert-baseline.txt`, 221 entries at introduction) because
the backlog predates the check: a new one fails, and a baselined one that
has been fixed must be removed from the file, exactly as
`kernel-coverage-allow.txt` requires. If the behaviour genuinely does not
exist, make the step fail loudly and park the scenario line -- see
`specs/escalations/audit-emission-gap.md` for the pattern.
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
STEPS = ROOT / "crates" / "kiseki-acceptance" / "tests" / "steps"
INERT_BASELINE = pathlib.Path(__file__).resolve().parent / (
    "self-witnessing-inert-baseline.txt"
)


def reachable_then_lines() -> set[tuple[str, int]]:
    """`(file, attribute line)` for every step a scenario can reach.

    Reuses `unbound-steps.py` rather than reimplementing Gherkin matching:
    one definition of "reachable" is the point, and that script already
    expands Scenario Outlines.
    """
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "unbound_steps", pathlib.Path(__file__).resolve().parent / "unbound-steps.py"
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    lines = mod.gherkin_lines()
    out: set[tuple[str, int]] = set()
    for path, line, _kind, is_regex, body in mod.definitions():
        if is_regex:
            try:
                ok = any(re.compile(body).search(c) for c in lines)
            except re.error:
                ok = False
        else:
            ok = body in lines
        if ok:
            out.add((path.name, line))
    return out

# `Then` attributes, literal or regex, single- or multi-line. An attribute
# written across lines is the case a naive single-line pattern silently
# skips, which is how the pNFS site above survived the first sweep.
THEN_ATTR = re.compile(
    r'#\[then\s*\(\s*(?:regex\s*=\s*)?(?:r#".*?"#|r".*?"|".*?")\s*\)\s*\]'
    r"\s*\n(?:async\s+)?fn\s+(\w+)",
    re.S,
)
WRITE = re.compile(r"\b((?:w|world|_w)(?:\.\w+)+)\.(?:push|insert|append|extend)\s*\(")
ASSERT_OPEN = re.compile(r"\bassert(?:_eq|_ne)?!\s*\(")
ANY_ASSERT = re.compile(r"\bassert(?:_eq|_ne)?!|\bpanic!|\bunreachable!|\btodo!")
# Any mention of the world binding. Absence means the body cannot be
# observing system state, whatever else it does.
WORLD = re.compile(r"\b(?:w|world|_w)\b")
LINE_COMMENT = re.compile(r"//.*")


def balanced(src: str, open_at: int, pair: str = "{}") -> str:
    """Text inside the delimiter pair that opens at or after `open_at`."""
    start = src.find(pair[0], open_at)
    if start < 0:
        return ""
    depth, i = 0, start
    while i < len(src):
        if src[i] == pair[0]:
            depth += 1
        elif src[i] == pair[1]:
            depth -= 1
            if depth == 0:
                return src[start + 1 : i]
        i += 1
    return ""


def assert_arguments(body: str) -> list[str]:
    """Each assertion's argument text, paren-matched rather than regexed.

    A regex to the first `);` runs past the end of a multi-line assert and
    swallows later statements, which produces false positives.
    """
    out = []
    for match in ASSERT_OPEN.finditer(body):
        out.append(balanced(body, match.end() - 1, "()"))
    return out


def main() -> int:
    if not STEPS.is_dir():
        print(f"self-witnessing-steps: FAIL -- no step directory at {STEPS}")
        return 1

    findings: list[tuple[str, int, str, str, str]] = []
    inert: list[tuple[str, int, str, str]] = []
    reachable = reachable_then_lines()
    scanned = 0
    for path in sorted(STEPS.glob("*.rs")):
        src = path.read_text()
        for match in THEN_ATTR.finditer(src):
            scanned += 1
            name = match.group(1)
            line = src[: match.start()].count("\n") + 1
            body = balanced(src, match.end())
            written = {m.group(1) for m in WRITE.finditer(body)}
            if not written:
                # Inert: never mentions the world, so not an observation.
                # Only meaningful for a step a scenario reaches -- an
                # unreachable one is dead code and `unbound-steps.py` owns
                # it. The attribute line and the `fn` line can differ by a
                # line or two, so allow a small window when matching.
                bare = LINE_COMMENT.sub("", body).strip()
                if WORLD.search(bare):
                    continue
                if not any((path.name, cand) in reachable
                           for cand in range(line - 1, line + 3)):
                    continue
                shape = "inert-locals" if ANY_ASSERT.search(bare) else "inert-empty"
                inert.append((path.name, name, shape, f"{len(bare)} chars"))
                continue
            args = assert_arguments(body)
            self_witnessed = sorted(p for p in written if any(p in a for a in args))
            if self_witnessed:
                findings.append(
                    (path.name, line, name, "self-witness", self_witnessed[0])
                )
            elif not ANY_ASSERT.search(body):
                findings.append(
                    (path.name, line, name, "write-only", sorted(written)[0])
                )

    if not scanned:
        print("self-witnessing-steps: FAIL -- parsed no Then definitions")
        return 1

    # --- inert shape: shrink-only baseline ---
    inert_keys = {f"{f}::{n}" for f, n, _s, _d in inert}
    baseline = set()
    if INERT_BASELINE.is_file():
        baseline = {
            l.strip()
            for l in INERT_BASELINE.read_text().split("\n")
            if l.strip() and not l.lstrip().startswith("#")
        }
    if "--update-inert" in sys.argv:
        body = "\n".join(
            [
                "# Reachable `Then` steps whose body never mentions the world, so",
                "# they assert nothing about the system (see the module docstring).",
                "# Shrink-only: a new entry fails the gate, and an entry that has",
                "# been fixed must be deleted from this file.",
                "# Regenerate deliberately with --update-inert; never to silence a",
                "# new finding.",
            ]
            + sorted(inert_keys)
        )
        INERT_BASELINE.write_text(body + "\n")
        print(f"self-witnessing-steps: wrote {len(inert_keys)} inert entries")
        return 0

    new_inert = sorted(inert_keys - baseline)
    fixed_inert = sorted(baseline - inert_keys)
    inert_failed = False
    if new_inert:
        inert_failed = True
        print(
            f"self-witnessing-steps: FAIL -- {len(new_inert)} new inert Then step(s). "
            f"A reachable Then whose body never mentions the world asserts nothing "
            f"about the system; it runs on every lane and reports green for nothing."
        )
        for key in new_inert:
            shape = next(s for f, n, s, _d in inert if f"{f}::{n}" == key)
            print(f"  {key}  [{shape}]")
    if fixed_inert:
        inert_failed = True
        print(
            f"self-witnessing-steps: FAIL -- {len(fixed_inert)} baselined inert "
            f"step(s) no longer qualify. The baseline is shrink-only: delete them "
            f"from {INERT_BASELINE.name}."
        )
        for key in fixed_inert:
            print(f"  {key}")

    if findings:
        print(
            f"self-witnessing-steps: FAIL -- {len(findings)} Then step(s) assert on "
            f"state they wrote themselves (of {scanned} scanned). Such a step passes "
            f"whether or not production does the thing it is named for: assert on a "
            f"production side-effect, or make the step fail loudly and park the "
            f"scenario line."
        )
        for file, line, name, shape, target in findings:
            print(f"  {file}:{line}  {name}  [{shape}]  writes+asserts {target}")
        return 1


    if inert_failed:
        return 1

    print(
        f"self-witnessing-steps: OK ({scanned} Then definitions, 0 self-witnessing, "
        f"{len(inert_keys)} inert at the baseline)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
