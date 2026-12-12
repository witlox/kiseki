#!/usr/bin/env python3
"""Report BDD step definitions that no scenario can reach.

`tests/acceptance.rs` turns on cucumber's `fail_on_skipped`, which catches
the *forward* direction: a scenario whose steps are undefined can no longer
be reported as "skipped" and pass. Nothing catches the reverse -- a step
definition that no Gherkin line matches. That direction matters for the same
reason: an unreachable step is never run, so whatever it asserts (or
fabricates) is invisible until someone writes a scenario that binds it, at
which point it passes without having tested anything.

Two found during enforcement-parity phase 18f were doing exactly that:
`advisory.rs` decided the I-WA16 hint cap in the test (`if tuples > 4096`)
and the I-WA17 rate limit (`if count > 10`), both with the policy hardcoded
and the verdict written straight into the world. A scenario written against
either would have gone green with production still silently truncating. A
third set -- 16 steps covering the whole `AccessRequest` approve/deny
lifecycle -- had never been bound, so the I-T1 `can_access` gate was
unexercised by the suite.

This is a ratchet, not a hard zero: the count is large and shrinking it is
its own work. The ceiling may only go down.

Matching is deliberately generous, so the number is a floor:
  - a plain-string step attribute must match a Gherkin line exactly;
  - a `regex = ` attribute must match some line by search;
  - `Scenario Outline` placeholders are expanded against every cell value
    appearing in any `Examples:` table in the same file, so a step is
    counted bound if *any* substitution reaches it.
A step reported here is therefore unreachable under a reading that tries
hard to reach it.
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
FEATURES = ROOT / "specs" / "features"
STEPS = ROOT / "crates" / "kiseki-acceptance" / "tests" / "steps"
CEILING = pathlib.Path(__file__).resolve().parent / "unbound-steps-ceiling.txt"

STEP_LINE = re.compile(r"^(?:Given|When|Then|And|But)\s+(.*)$")
STEP_ATTR = re.compile(
    r"#\[(given|when|then)\s*\(\s*(regex\s*=\s*)?(?:r#\"|r\"|\")(.*?)(?:\"#|\")\s*\)\s*\]",
    re.S,
)


def gherkin_lines() -> set[str]:
    """Every step line in the suite, with outline placeholders expanded."""
    out: set[str] = set()
    for feature in sorted(FEATURES.glob("*.feature")):
        lines = feature.read_text().splitlines()
        cells: set[str] = set()
        in_examples = False
        for raw in lines:
            text = raw.strip()
            if text.startswith("Examples:"):
                in_examples = True
                continue
            if in_examples and text.startswith("|"):
                cells.update(c.strip() for c in text.strip("|").split("|"))
                continue
            if text and not text.startswith("|"):
                in_examples = False
        for raw in lines:
            match = STEP_LINE.match(raw.strip())
            if not match:
                continue
            step = match.group(1).strip()
            out.add(step)
            names = re.findall(r"<([^>]+)>", step)
            if not names:
                continue
            for value in cells:
                filled = step
                for name in names:
                    filled = filled.replace(f"<{name}>", value)
                out.add(filled)
    return out


def definitions() -> list[tuple[pathlib.Path, int, str, bool, str]]:
    found = []
    for src_path in sorted(STEPS.glob("*.rs")):
        src = src_path.read_text()
        for match in STEP_ATTR.finditer(src):
            found.append(
                (
                    src_path,
                    src[: match.start()].count("\n") + 1,
                    match.group(1),
                    bool(match.group(2)),
                    match.group(3),
                )
            )
    return found


def main() -> int:
    lines = gherkin_lines()
    defs = definitions()
    if not lines or not defs:
        print("unbound-steps: FAIL -- found no features or no step definitions")
        return 1

    unbound = []
    for path, line, kind, is_regex, body in defs:
        if is_regex:
            try:
                pattern = re.compile(body)
            except re.error:
                continue  # not our job to police unparseable regexes
            reached = any(pattern.search(candidate) for candidate in lines)
        else:
            reached = body in lines
        if not reached:
            unbound.append((path, line, kind, body))

    count = len(unbound)
    print(f"unbound-steps: {len(defs)} definitions, {len(lines)} gherkin lines "
          f"(outlines expanded), {count} unreachable")

    if "--list" in sys.argv:
        by_file: dict[str, list[tuple[int, str, str]]] = {}
        for path, line, kind, body in unbound:
            by_file.setdefault(path.name, []).append((line, kind, body))
        for name in sorted(by_file, key=lambda n: -len(by_file[n])):
            print(f"\n--- {name} ({len(by_file[name])}) ---")
            for line, kind, body in sorted(by_file[name]):
                print(f"  :{line:<5} {kind:<5} {body[:100]}")

    if not CEILING.exists():
        print(f"unbound-steps: FAIL -- missing ceiling file {CEILING}")
        return 1
    ceiling = int(
        next(
            l for l in CEILING.read_text().splitlines()
            if l.strip() and not l.lstrip().startswith("#")
        ).strip()
    )

    if count > ceiling:
        print(
            f"unbound-steps: FAIL -- {count} unreachable step definitions, "
            f"ceiling is {ceiling}. A new step definition that no scenario "
            f"binds is dead code: bind it to a scenario, or if the behaviour "
            f"is unbuilt make the step fail loudly and tag the scenario "
            f"@deferred-feature. Run with --list to see them."
        )
        return 1
    if count < ceiling:
        print(
            f"unbound-steps: FAIL -- {count} unreachable, ceiling is "
            f"{ceiling}. The ceiling only ratchets down: lower it to "
            f"{count} in {CEILING.name} in the same commit."
        )
        return 1
    print(f"unbound-steps: OK ({count} unreachable, at the ceiling)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
