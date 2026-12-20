#!/usr/bin/env python3
"""Gate: every Anneal-verified kernel function must be reachable from
production code.

An Anneal receipt proves a theorem about a function body. It says nothing
about whether anything *calls* that body. A kernel function with no caller is
a proof that protects code the shipped system never executes -- the proof is
valid, the guarantee is empty.

Two depths are measured, because the first is not enough:

  depth 1  the kernel function is referenced from production code outside its
           own defining file.

  depth 2  at least one of those referencing functions ("wrappers") is itself
           reachable -- either referenced from somewhere other than its own
           body, or a framework/ABI entry point (see ROOTS below).

Depth 1 alone is misleading. A 2026-12-11 boundary audit found rules that pass
depth 1 while their only wrapper has zero callers -- the rule is "reachable"
from a function nothing invokes, so the shipped system still does not enforce
it. Four of those were shipping blockers (device removal with live chunks,
retention holds not blocking GC, audit not gating delta GC, learner promotion
without catch-up). Depth-2 failures are therefore reported separately and
prominently rather than folded into the orphan count.

Reference detection, three shapes -- a bare word match is NOT used, because a
mention in prose would count as a caller:

  call      `name(`
  import    `use ...::name`
  path-ref  `::name` NOT followed by `(` -- a function passed as a value.
            Required for `.all(kernel::is_ascii_byte)` and for axum-style
            `get(handler)` route registration. Before 2026-12-12 this shape
            was missed, which made two already-enforced SPIFFE predicates
            (`is_ascii_byte`, `is_ascii_lowercase_byte`) read as orphans.

ROOTS -- functions that are entry points even with no in-tree caller. A
wrapper in this set is live at depth 2 by definition:

  * `fn main`
  * `#[no_mangle]` / `pub extern "C" fn` -- the caller is C, out of tree by
    design (ADR-043).
  * methods in `impl <FrameworkTrait> for T` blocks, where the trait is
    dispatched by generated or external code: tonic services (any trait whose
    name ends in `Service`), `fuser::Filesystem`, and the openraft storage /
    network traits.

PRODUCTION vs TEST. `#[cfg(test)] mod ...` regions and everything under
`crates/*/tests/` are indexed but marked test-only. They never satisfy depth 1
or depth 2; instead a rule reachable *only* from test code is reported in its
own bucket, because "a test calls it" is precisely the condition this gate
exists to distinguish from "the shipped path calls it".

Caveat, stated rather than hidden: this is a regex approximation of a call
graph, not a compiler-accurate one. Enclosing-function attribution picks the
nearest preceding `fn` in the same file. Dynamic dispatch through traits is
resolved by name, so a trait method implemented in many places collapses to
one node. `impl` blocks are closed on a column-0 `}`, which holds for
rustfmt'd code (enforced by `make rust-fmt-check`). Treat depth-2 output as a
strong signal to inspect, not as proof.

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
# `pub(crate)`, `pub(super)` and `pub(in path)` are visibilities too: before
# 2026-12-20 only bare `pub` matched, so a restricted-visibility function's
# body was credited to whatever preceded it (often `<module>`, always live).
ANY_FN = re.compile(
    r'^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|unsafe|safe|async|extern\s+"[^"]*")\s+)*fn\s+([a-z_][a-z_0-9]*)'
)

# `impl <Trait> for <Type>` -- captures the trait path. Generic args on either
# side are tolerated.
IMPL_TRAIT = re.compile(
    r"^\s*impl\s*(?:<[^>]*>\s*)?"
    r"([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*)"
    r"\s*(?:<[^>]*>)?\s+for\s+"
)
BLOCK_CLOSE = re.compile(r"^\}")
CFG_TEST = re.compile(r"^\s*#\[cfg\(test\)\]")
MOD_DECL = re.compile(r"^\s*(?:pub\s+)?mod\s+")
NO_MANGLE = re.compile(r"^\s*#\[(?:unsafe\s*\()?\s*no_mangle")
EXTERN_C_FN = re.compile(r'^\s*pub\s+(?:(?:const|unsafe|safe)\s+)*extern\s+"C"\s+fn\s+')

# Traits whose methods are invoked by generated or external code, so an
# in-tree caller is not expected to exist.
FRAMEWORK_TRAITS = frozenset(
    {
        "Filesystem",  # fuser
        "RaftStorage",  # openraft
        "RaftLogStorage",
        "RaftLogReader",
        "RaftStateMachine",
        "RaftSnapshotBuilder",
        "RaftNetwork",
        "RaftNetworkFactory",
    }
)
# tonic-build generates `trait <Name>Service` and dispatches the impl.
FRAMEWORK_TRAIT_SUFFIXES = ("Service",)


def strip_comments(line: str) -> str:
    """Drop line comments and doc comments so prose never counts as a call."""
    s = line.lstrip()
    if s.startswith(("//", "#!", "#[")):
        return ""
    return line.split("//", 1)[0]


def src_files() -> list[Path]:
    """Production sources plus integration-test sources.

    Test sources are indexed so that a rule reachable only from a test can be
    *named* as such rather than silently vanishing into the orphan bucket.
    """
    out = [p for p in REPO.glob("crates/*/src/**/*.rs") if p.is_file()]
    out += [p for p in REPO.glob("crates/*/tests/**/*.rs") if p.is_file()]
    return sorted(out)


def kernel_files() -> list[Path]:
    return sorted(REPO.glob("crates/*/src/*_kernel.rs"))


def is_framework_trait(trait: str) -> bool:
    bare = trait.rsplit("::", 1)[-1]
    return bare in FRAMEWORK_TRAITS or bare.endswith(FRAMEWORK_TRAIT_SUFFIXES)


def _test_lines(lines: list[str]) -> set[int]:
    """1-based line numbers that sit inside a `#[cfg(test)]` item.

    Each `#[cfg(test)]` region runs from the attribute to the closing brace at
    the SAME indentation -- rustfmt puts the `}` of a top-level `mod tests` in
    column 0, which makes this reliable without brace counting (brace counting
    drifts on `{}` inside `format!` string literals, which test code is full
    of). An attribute on a block-less item (`#[cfg(test)] use ...;`) covers
    only its own item.

    Spans, not a single cut-to-EOF: `crates/kiseki-gateway/src/pnfs.rs` has a
    `#[cfg(test)] mod` at :1056 followed by 381 more lines of production code
    containing 4 `pub fn`. A cut-to-EOF marked those as test and would have
    mis-reported any rule they enforce.
    """
    out: set[int] = set()
    n = len(lines)
    i = 0
    while i < n:
        if not CFG_TEST.match(lines[i]):
            i += 1
            continue
        indent = len(lines[i]) - len(lines[i].lstrip())
        # Find the attributed item, skipping further attributes and blanks.
        j = i + 1
        while j < n and (lines[j].lstrip().startswith("#[") or not lines[j].strip()):
            j += 1
        if j >= n:
            out.add(i + 1)
            break
        if "{" not in lines[j]:
            # Block-less item: covers itself only.
            for m in range(i, j + 1):
                out.add(m + 1)
            i = j + 1
            continue
        end = n - 1
        k = j + 1
        while k < n:
            stripped = lines[k].strip()
            cur_indent = len(lines[k]) - len(lines[k].lstrip())
            if stripped == "}" and cur_indent == indent:
                end = k
                break
            k += 1
        for m in range(i, end + 1):
            out.add(m + 1)
        i = end + 1
    return out


def build_index(files: list[Path]) -> tuple[dict, set[str]]:
    """Map each file to (line_no, text, enclosing_fn, is_test) rows.

    Also returns the ROOT set: 'relpath::fn' for every framework or ABI entry
    point, which is live at depth 2 without an in-tree caller.
    """
    index: dict[Path, list] = {}
    roots: set[str] = set()
    for p in files:
        rel = p.relative_to(REPO).as_posix()
        lines = p.read_text(errors="replace").splitlines()
        # Everything under crates/*/tests/ is test code in its entirety.
        file_is_test = "/tests/" in f"/{rel}"
        tlines = (
            set(range(1, len(lines) + 1)) if file_is_test else _test_lines(lines)
        )

        rows = []
        current = None
        impl_trait = None
        pending_no_mangle = False
        for i, raw in enumerate(lines, 1):
            m = IMPL_TRAIT.match(raw)
            if m:
                impl_trait = m.group(1)
            elif BLOCK_CLOSE.match(raw):
                # Column-0 `}` closes the impl block (rustfmt guarantees this).
                impl_trait = None

            fm = ANY_FN.match(raw)
            if fm:
                current = fm.group(1)
                in_production = i not in tlines
                is_root = (
                    current == "main"
                    or pending_no_mangle
                    or bool(EXTERN_C_FN.match(raw))
                    or (impl_trait is not None and is_framework_trait(impl_trait))
                )
                if is_root and in_production:
                    roots.add(f"{rel}::{current}")

            pending_no_mangle = bool(NO_MANGLE.match(raw))
            rows.append((i, strip_comments(raw), current, i in tlines))
        index[p] = rows
    return index, roots


USE_START = re.compile(r"^\s*(pub(?:\([^)]*\))?\s+)?use\b")


def _crate_of(p: Path) -> str:
    """`crates/<name>` for a source path (the last `crates` segment, so the
    self-test's fixture crates under `target/` are told apart too)."""
    parts = p.relative_to(REPO).parts
    idx = [i for i, part in enumerate(parts) if part == "crates"]
    return "/".join(parts[: idx[-1] + 2]) if idx else ""


def referencing_fns(
    name: str,
    index: dict,
    *,
    exclude_file: Path | None = None,
    exclude_fn: tuple[Path, str] | None = None,
    include_tests: bool = False,
    _seen: set[str] | None = None,
) -> set[str]:
    """Functions (as 'relpath::fn') that call or path-reference `name`.

    `exclude_file` drops a whole file (used at depth 1 to ignore the kernel's
    own definitions). `exclude_fn` drops just one function body (used at depth
    2 so a wrapper's own recursion does not make it look reachable, while a
    sibling in the SAME file still counts -- before 2026-12-12 the whole file
    was excluded, which wrongly reported live wrappers like
    `pnfs_ds_server.rs::process_ds_op` as having no callers).

    A `use` statement is an import, never a caller, wherever it stands and
    however many lines it spans (escalation 2026-12-20 and its review: before,
    a module-level `use` recorded the pseudo-caller `<module>`, always live).
    Callers under the kernel's own name are found by the scan anyway. An `as`
    alias is chased to its callers, within the scope its visibility allows: a
    private `use` its own file, `pub(...)` its crate, `pub` the repository.
    `_seen` stops alias cycles.
    """
    seen = set(_seen or ()) | {name}
    call = re.compile(rf"\b{re.escape(name)}\s*\(")
    alias = re.compile(rf"\b{re.escape(name)}\s+as\s+([A-Za-z_][A-Za-z_0-9]*)")
    path_ref = re.compile(rf"::\s*{re.escape(name)}\b(?!\s*\()")
    out = set()
    aliases: list[tuple[str, Path, str]] = []
    for p, rows in index.items():
        if exclude_file is not None and p == exclude_file:
            continue
        rel = p.relative_to(REPO).as_posix()
        in_use: str | None = None  # visibility of the open `use`, if any
        for _lineno, text, encl, is_test in rows:
            if not text:
                continue
            m = USE_START.match(text)
            if m or in_use is not None:
                vis = in_use if in_use is not None else (m.group(1) or "").strip()
                in_use = None if ";" in text else vis
                a = alias.search(text)
                if a and (include_tests or not is_test):
                    aliases.append((vis, p, a.group(1)))
                continue
            if is_test and not include_tests:
                continue
            if exclude_fn is not None and p == exclude_fn[0] and encl == exclude_fn[1]:
                continue
            if call.search(text) or path_ref.search(text):
                out.add(f"{rel}::{encl or '<module>'}")
    for vis, p, local in aliases:
        if local in seen:
            continue
        if vis == "pub":
            scope = index
        elif vis.startswith("pub("):
            crate = _crate_of(p)
            scope = {q: r for q, r in index.items() if _crate_of(q) == crate}
        else:
            scope = {p: index[p]}
        out |= referencing_fns(
            local,
            scope,
            exclude_file=exclude_file,
            exclude_fn=exclude_fn,
            include_tests=include_tests,
            _seen=seen,
        )
    return out


def wrapper_is_live(w: str, index: dict, roots: set[str]) -> bool:
    """Is wrapper `w` ('relpath::fn') reachable from production?"""
    wfn = w.rsplit("::", 1)[1]
    if wfn == "<module>":
        # Module-level code that is not a `use` (a `const` or `static`
        # initialiser) is evaluated with the module: live.
        return True
    if w in roots:
        return True
    wpath = REPO / w.rsplit("::", 1)[0]
    return bool(referencing_fns(wfn, index, exclude_fn=(wpath, wfn)))


def wrapper_is_test_reachable(w: str, index: dict) -> bool:
    wfn = w.rsplit("::", 1)[1]
    if wfn == "<module>":
        return False
    wpath = REPO / w.rsplit("::", 1)[0]
    return bool(
        referencing_fns(wfn, index, exclude_fn=(wpath, wfn), include_tests=True)
    )


ALLOW_HEADER = [
    "# Anneal-verified kernel functions with no production caller",
    "# (depth 1: no call, import, or path-reference anywhere in production",
    "# code outside the kernel's own file. `#[cfg(test)] mod` regions and",
    "# crates/*/tests/ do NOT count as production).",
    "#",
    "# Each line is a proof that currently protects unreachable code.",
    "# Wire the function into its production call path and delete the",
    "# line, or drop the function and its spec. Regenerate with:",
    "#     python3 verification/kernel-coverage.py --update-allow",
    "#",
    "# An entry blocked on unlanded design work carries an inline",
    "#   # blocked: ADR-0xx",
    "# annotation, so a deferral is visible rather than silent.",
    "#",
    "# NOTE: passing depth 1 is not sufficient. Run --report to list",
    "# rules reachable ONLY through a wrapper nothing calls, and rules",
    "# reachable ONLY from test code.",
    "#",
]


def classify(
    fn: str, kpath: Path, index: dict, roots: set[str]
) -> tuple[str, list[str]]:
    """The verdict for kernel function `fn` defined in `kpath`.

    Returns `(verdict, via)`, verdict one of:
      "live"       a referencing function is reachable from production;
      "dead"       referenced only from functions nothing calls;
      "test_only"  referenced in production only from functions that tests
                   reach, or only from test code;
      "orphan"     not referenced from production at all (depth 1); `via`
                   lists any test-code referrers.
    """
    wrappers = referencing_fns(fn, index, exclude_file=kpath)
    if not wrappers:
        tw = referencing_fns(fn, index, exclude_file=kpath, include_tests=True)
        return "orphan", sorted(tw)
    live = [w for w in sorted(wrappers) if wrapper_is_live(w, index, roots)]
    if live:
        return "live", live
    reachable_in_tests = [
        w for w in sorted(wrappers) if wrapper_is_test_reachable(w, index)
    ]
    if reachable_in_tests:
        return "test_only", reachable_in_tests
    return "dead", sorted(wrappers)


SELF_TEST_KERNEL = """\
pub fn rule_live() -> bool { true }
pub fn rule_dead() -> bool { true }
pub fn rule_const() -> bool { true }
pub fn rule_test() -> bool { true }
pub fn rule_unused_import() -> bool { true }
pub fn rule_alias() -> bool { true }
pub fn rule_test_caller() -> bool { true }
pub fn rule_crate_dead() -> bool { true }
pub fn rule_super_live() -> bool { true }
pub fn rule_pub_alias() -> bool { true }
pub fn rule_private_alias() -> bool { true }
pub fn rule_crate_alias() -> bool { true }
pub fn rule_late_use() -> bool { true }
pub fn rule_in_fn() -> bool { true }
pub fn rule_self_alias() -> bool { true }
pub fn rule_multiline_alias() -> bool { true }
"""

SELF_TEST_USER = """\
use crate::k_kernel::{rule_const, rule_dead, rule_live, rule_test_caller, rule_unused_import};
use crate::k_kernel::rule_alias as aliased;
use crate::k_kernel::{rule_crate_dead, rule_super_live};
pub use crate::k_kernel::rule_pub_alias as exported;
use crate::k_kernel::rule_private_alias as private_alias;
pub(crate) use crate::k_kernel::rule_crate_alias as crate_alias;
use crate::k_kernel::rule_self_alias as rule_self_alias;
use crate::k_kernel::{
    rule_multiline_alias as multi,
};

const LIMIT: bool = rule_const();

pub fn live_caller() -> bool {
    rule_live() && aliased() && rule_self_alias() && multi()
}

fn dead_caller() -> bool {
    rule_dead()
}

fn tested_caller() -> bool {
    rule_test_caller()
}

pub(crate) fn crate_caller() -> bool {
    rule_crate_dead()
}

pub(super) fn super_caller() -> bool {
    rule_super_live()
}

fn main() {
    live_caller();
    super_caller();
    other_live();
}

use crate::k_kernel::rule_late_use;

fn dead_inner() -> bool {
    use crate::k_kernel::rule_in_fn;
    rule_in_fn()
}

fn never_called() -> bool {
    rule_late_use()
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        super::tested_caller();
        crate::k_kernel::rule_test();
    }
}
"""

SELF_TEST_OTHER = """\
pub fn other_live() -> bool {
    exported() && private_alias()
}
"""

SELF_TEST_FAR = """\
fn main() {
    crate_alias();
}
"""

SELF_TEST_EXPECT = {
    "rule_live": "live",
    "rule_dead": "dead",
    "rule_const": "live",
    "rule_test": "orphan",
    "rule_unused_import": "orphan",
    "rule_alias": "live",
    "rule_test_caller": "test_only",
    "rule_crate_dead": "dead",
    "rule_super_live": "live",
    # review F5: a `pub use` alias is chased across files...
    "rule_pub_alias": "live",
    # ...a private alias only within its own file (another file's call of
    # the same name is someone else's function)...
    "rule_private_alias": "orphan",
    # ...and a `pub(crate)` alias only within its crate.
    "rule_crate_alias": "orphan",
    # review F1: a `use` after the first fn is still an import, not a call
    # (it follows the live `main`, so crediting it to `main` would show).
    "rule_late_use": "dead",
    "rule_in_fn": "dead",
    # review F3: a self-alias must not recurse forever.
    "rule_self_alias": "live",
    # review F2: an alias on a continuation line of a multi-line `use`.
    "rule_multiline_alias": "live",
}


def self_test() -> int:
    """Classify a synthetic crate and compare with the expected verdicts.

    Pins the module-level `use` resolution (escalation 2026-12-20): an import
    is not a caller; the functions in that file that call the kernel are.
    """
    import shutil

    root = REPO / "target" / "test-tmp" / "kernel-coverage-self-test"
    shutil.rmtree(root, ignore_errors=True)
    src = root / "crates" / "fixture" / "src"
    src.mkdir(parents=True)
    kpath = src / "k_kernel.rs"
    kpath.write_text(SELF_TEST_KERNEL)
    (src / "user.rs").write_text(SELF_TEST_USER)
    (src / "other.rs").write_text(SELF_TEST_OTHER)
    far = root / "crates" / "fixture_far" / "src"
    far.mkdir(parents=True)
    (far / "far.rs").write_text(SELF_TEST_FAR)
    try:
        index, roots = build_index(sorted(root.glob("crates/*/src/*.rs")))
        failed = 0
        for fn, want in SELF_TEST_EXPECT.items():
            got, via = classify(fn, kpath, index, roots)
            if got != want:
                failed += 1
                print(f"self-test FAIL {fn}: want {want}, got {got} via {via}")
        print(
            f"kernel-coverage self-test: {len(SELF_TEST_EXPECT) - failed}/"
            f"{len(SELF_TEST_EXPECT)} verdicts as expected"
        )
        return 1 if failed else 0
    finally:
        shutil.rmtree(root, ignore_errors=True)


def main() -> int:
    args = sys.argv[1:]
    if "--self-test" in args:
        return self_test()
    update = "--update-allow" in args
    report = "--report" in args

    kfiles = kernel_files()
    if not kfiles:
        raise SystemExit("error: no *_kernel.rs files found -- wrong repo root?")
    index, roots = build_index(src_files())

    total = 0
    orphans: list[str] = []
    dead_wrapper: list[tuple[str, list[str]]] = []
    test_only: list[tuple[str, list[str]]] = []

    for path in kfiles:
        stem = path.stem
        for fn in PUB_FN.findall(path.read_text(errors="replace")):
            total += 1
            verdict, via = classify(fn, path, index, roots)
            if verdict == "orphan":
                orphans.append(f"{stem}::{fn}")
                if via:
                    test_only.append((f"{stem}::{fn}", via))
            elif verdict == "test_only":
                test_only.append((f"{stem}::{fn}", via))
            elif verdict == "dead":
                dead_wrapper.append((f"{stem}::{fn}", via))

    allow = set()
    if ALLOW.is_file():
        allow = {
            # Tolerate an inline `# blocked: ADR-0xx` annotation.
            ln.split("#", 1)[0].strip()
            for ln in ALLOW.read_text().splitlines()
            if ln.strip() and not ln.lstrip().startswith("#")
        }
        allow.discard("")

    if update:
        ALLOW.write_text(
            "\n".join(
                ALLOW_HEADER
                + [f"# {len(set(orphans))} entries.", ""]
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
        f"{len(dead_wrapper)} reachable ONLY via a wrapper nothing calls; "
        f"{len(test_only)} reachable ONLY from test code"
    )

    if report:
        if dead_wrapper:
            print(
                "\ndepth-2 findings -- proven rule is referenced, but only from a "
                "function with no callers of its own:",
                file=sys.stderr,
            )
            for name, ws in sorted(dead_wrapper):
                print(f"  {name}", file=sys.stderr)
                for w in ws:
                    print(f"      via {w}  (no callers)", file=sys.stderr)
        if test_only:
            print(
                "\ntest-only findings -- proven rule is reached, but only from "
                "`#[cfg(test)]` code or crates/*/tests/. A test calling the rule "
                "is not the shipped path enforcing it:",
                file=sys.stderr,
            )
            for name, ws in sorted(test_only):
                print(f"  {name}", file=sys.stderr)
                for w in ws:
                    print(f"      via {w}  (test only)", file=sys.stderr)
        print(f"\nroot entry points indexed: {len(roots)}", file=sys.stderr)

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
            "only through a wrapper nothing calls, and "
            f"{len(test_only)} are reachable only from test code. These are NOT "
            "gated yet (see specs/implementation/enforcement-parity.md Phase 22b) "
            "but several such cases were shipping blockers in the 2026-12-11 "
            "audit. Run with --report to list them.",
            file=sys.stderr,
        )
    return rc


if __name__ == "__main__":
    sys.exit(main())
