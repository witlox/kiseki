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

There is none since 2027-01-02, when 1,682 of 3,794 definitions were taken out,
and there may be none.

A scenario that is deferred does not count: it is a specification, and a step
that only it has would be code that never runs.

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

# A scenario with one of these tags never runs (`acceptance.rs`).
DEFERRED = {"@deferred-feature", "@e2e-deferred"}
STEP_LINE = re.compile(r"^(?:Given|When|Then|And|But)\s+(.*)$")
STEP_ATTR = re.compile(
    r"#\[(given|when|then)\s*\(\s*(regex\s*=\s*)?(?:r#\"|r\"|\")(.*?)(?:\"#|\")\s*\)\s*\]",
    re.S,
)


def lines_that_run(feature: pathlib.Path) -> list[str]:
    """A feature without its deferred scenarios: a specification needs no steps."""
    kept: list[str] = []
    of_feature: set[str] = set()
    tags: set[str] = set()
    runs = True
    for raw in feature.read_text().splitlines():
        text = raw.strip()
        if text.startswith("@"):
            tags |= set(text.split())
        elif text.startswith("Feature:"):
            of_feature, tags = tags, set()
        elif re.match(r"(Background|Scenario|Scenario Outline):", text):
            runs, tags = not DEFERRED & (tags | of_feature), set()
        if runs:
            kept.append(raw)
    return kept


def gherkin_lines() -> set[str]:
    """Every step line that runs, with outline placeholders expanded."""
    out: set[str] = set()
    for feature in sorted(FEATURES.glob("*.feature")):
        lines = lines_that_run(feature)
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
    for src_path in sorted(STEPS.rglob("*.rs")):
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

    for path, line, kind, body in unbound:
        print(f"  {path.name}:{line} {kind} {body[:100]}")
    if unbound:
        print(
            "unbound-steps: FAIL -- no scenario binds the definitions above. "
            "Bind each to a scenario, or take it out."
        )
        return 1
    print("unbound-steps: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
