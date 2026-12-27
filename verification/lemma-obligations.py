#!/usr/bin/env python3
"""Phase 24 step 1: one obligation row per safety lemma, and no verdict
above the evidence its row records.

The theorem (`specs/theorem.md`) derives the safety clauses from its safety
lemmas. Whether the shipped code meets each lemma is a separate question.
This gate keeps the answer in one machine-checked table: the
`lemma-obligations` section of `specs/architecture/enforcement-map.md`.

Columns:

    | lemma | clause | enforcement point | Anneal unit | kernel ⇒ lemma bridge |
    | caller evidence | mutant | verdict | notes |

Each column is `—` (nothing yet) or evidence the gate can locate:

* enforcement point: `path::symbol` entries separated by `; `. The file
  exists and the symbol occurs in it.
* Anneal unit: `inplace_*` names separated by `, `. The unit directory
  exists and its README row claims the lemma.
* kernel ⇒ lemma bridge: Lean declaration names. Each is in `verify.sh`'s
  `REPLAY_DECLS`.
  When the row names a unit, the bridge's module must restate a predicate
  of one of the row's units (a `-- kernel-bridge-sync: <unit>` marker), so a
  protocol bridge cannot stand in for a kernel => lemma bridge (Phase 25).
* caller evidence: free text with at least one citation, `path::function`,
  and after it, where one call or statement inside matters, ‹its text›. A line
  number is an error: it drifts, and nothing notices (2026-12-27: 77 of
  208 stood in a function that the row does not speak of). The file exists and defines the
  function (or struct, trait, const, …) outside its tests; the text is inside
  that function, line breaks and comments aside. Of several functions of one
  name in a file, one has to contain it.
* mutant: `killed (YYYY-MM-DD)` or `survived (YYYY-MM-DD)`, and
  `verification/mutants/<lemma>.patch` exists and still applies to the
  tree (`git apply --check`). A patch whose context drifted cannot be the
  mutant the verdict cites: I-CS1, I-N3, I-L15 and I-A6 had all stopped
  applying unnoticed by 2026-12-19 (D31a).

Scenario tags are computed, not typed: a scenario tagged `@lemma:<ID>` that
is not `@deferred-feature` or `@e2e-deferred` counts.

Verdicts, lowest first. A verdict needs the evidence on its line:

    UNCHECKED    nothing
    UNBUILT      notes name an issue (`#123`)
    PROVEN-ONLY  an Anneal unit, or a kernel ⇒ lemma bridge
    WIRED        an enforcement point, caller evidence and a killed mutant
    ENFORCED     every column: WIRED's, an Anneal unit and a kernel => lemma
                 bridge, at least one tagged scenario, and a killed mutant;
                 and the binding (2026-12-21): the point cites a `pub fn` of
                 the unit's kernel whose Spec.lean contract predicate the
                 lemma's own bridge (its name carries the ID) depends on,
                 plus a function kernel-coverage finds calling it directly

Limits of the binding, which is textual: "calling it directly" is a
name-based match (kernel-coverage's call graph), not reachability from a
production root; and a "killed" mutant is self-reported, the gate checks
only that its patch applies.

Limits of the caller evidence, which is textual too: that a call is written
in a function does not say when it runs, in which order, or that the sentence
around the citation is true. A text that occurs twice in a function does not
say which of the two is meant.

    lemma-obligations.py              # the gate
    lemma-obligations.py --self-test  # each rule for a citation fires on a plant

A row whose evidence cannot be located fails; it does not pass.
"""
from __future__ import annotations

import functools
import importlib.util
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
MAP = ROOT / "specs" / "architecture" / "enforcement-map.md"
FEATURES = ROOT / "specs" / "features"
VERIFY_SH = ROOT / "verification" / "verify.sh"
MUTANTS = ROOT / "verification" / "mutants"
BEGIN, END = "<!-- lemma-obligations:begin -->", "<!-- lemma-obligations:end -->"
VERDICTS = ["UNCHECKED", "UNBUILT", "PROVEN-ONLY", "WIRED", "ENFORCED"]
NONE = "—"
# The rows of section 5 that are no safety clause. Any other row has to be one
# that lemma-index.py checks, so a new clause cannot go unseen here.
NOT_SAFETY = {"P", "C", "ρ", "Π"}


def load(name: str, file: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / "verification" / file)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


_LOADED: dict = {}


def load_once(name: str, file: str):
    if name not in _LOADED:
        _LOADED[name] = load(name, file)
    return _LOADED[name]


def safety_lemmas() -> dict[str, str]:
    """lemma ID -> its clause, from the theorem's section-5 table."""
    index = load("lemma_index", "lemma-index.py")
    _, rows = index.table()
    unknown = set(rows) - set(index.SAFETY) - NOT_SAFETY
    if unknown:
        sys.exit(f"lemma-obligations: section 5 has rows this gate does not know: {sorted(unknown)}")
    return {iid: c for c in index.SAFETY for iid in rows.get(c, ([], 0))[0]}


def unit_claims() -> dict[str, set[str]]:
    """Anneal unit directory -> IDs its README row claims."""
    ia = load("invariant_attribution", "invariant-attribution.py")
    out: dict[str, set[str]] = {}
    for raw in ia.README.read_text(errors="replace").splitlines():
        m = ia.ROW.match(raw)
        if not m:
            continue
        cells = [c.strip() for c in m.group(2).split("|")]
        if len(cells) >= 6:
            unit = re.search(r"(inplace_[a-z0-9_]+)", cells[0])
            if unit:
                out.setdefault(unit.group(1), set()).update(ia.expand_ranges(cells[3])[0])
    return out


def unit_kernel_files(unit: str) -> set[pathlib.Path]:
    """The production source files an Anneal unit verifies, from its request."""
    import json

    req = ROOT / "verification" / unit / "request.json"
    if not req.is_file():
        return set()
    comp = json.loads(req.read_text())["compilation"]
    base = (req.parent / comp["source_root"]).resolve()
    return {(base / f).resolve() for f in comp.get("source_files", [comp["crate_root"]])}


_COVERAGE = None


def live_kernel_fn(path: pathlib.Path, fn: str) -> bool:
    """Whether kernel-coverage.py finds a live production caller of `fn`.

    The same classification `make kernel-coverage` uses: "live" means
    reachable from a production root, not only through a wrapper nothing
    calls, and not only from tests.
    """
    global _COVERAGE
    if _COVERAGE is None:
        kc = load("kernel_coverage", "kernel-coverage.py")
        index, roots = kc.build_index(kc.src_files())
        _COVERAGE = (kc, index, roots)
    kc, index, roots = _COVERAGE
    return kc.classify(fn, path, index, roots)[0] == "live"


def live_referrers(path: pathlib.Path, fn: str) -> set[str]:
    """`path::fn` names that call kernel `fn` directly, per kernel-coverage."""
    live_kernel_fn(path, fn)
    kc, index, roots = _COVERAGE
    verdict, via = kc.classify(fn, path, index, roots)
    return set(via) if verdict == "live" else set()


def _strip_lean(text: str) -> str:
    text = re.sub(r"/-.*?-/", "", text, flags=re.S)
    return re.sub(r"--[^\n]*", "", text)


def contract_predicates(unit: str, fn: str) -> set[str]:
    """The `Satisfies*` predicates the unit's Spec.lean contract binds to `fn`.

    Spec.lean names each verified function by a `rust-path-v1::<fn>` identity
    def, and the function's contract (`body.identity = <id>`) states the
    predicate its result satisfies.
    """
    spec = ROOT / "verification" / unit / "Spec.lean"
    if not spec.is_file():
        return set()
    text = _strip_lean(spec.read_text())
    ids = {
        m.group(1)
        for m in re.finditer(r'def (\w+) : String := "rust-path-v1::(\w+)"', text)
        if m.group(2) == fn
    }
    preds: set[str] = set()
    decl = r"\n(?=(?:noncomputable |private |protected )*(?:theorem|def|abbrev|structure|lemma) )"
    for block in re.split(decl, text):
        if any(re.search(rf"body\.identity = {re.escape(i)}\b", block) for i in ids):
            preds.update(re.findall(r"\b(Satisfies\w+)\b", block))
    # `SatisfiesPost` is the generic MIR post-condition every contract uses;
    # it names no lemma's predicate.
    return preds - {"SatisfiesPost"}


def bridge_reaches(decl: str, preds: set[str]) -> bool:
    """Whether bridge `decl` depends, through its module's defs, on one of `preds`."""
    module = decl.split(".")[-2]
    f = ROOT / "verification" / "theorem" / f"{module}.lean"
    if not f.is_file() or not preds:
        return False
    text = _strip_lean(f.read_text())
    blocks = {
        m.group(1): m.group(2)
        for m in re.finditer(
            r"\n(?:noncomputable |private |protected )*(?:def|theorem|abbrev|lemma|structure|inductive) (\w+)\b"
            r"(.*?)(?=\n(?:noncomputable |private |protected )*(?:def|theorem|abbrev|lemma|structure|inductive) |\Z)",
            text,
            re.S,
        )
    }
    seen: set[str] = set()
    todo = [decl.split(".")[-1]]
    while todo:
        name = todo.pop()
        if name in seen or name not in blocks:
            continue
        seen.add(name)
        words = set(re.findall(r"\b(\w+)\b", blocks[name]))
        if words & preds:
            return True
        todo.extend(w for w in words if w in blocks)
    return False


def lemma_token(lemma: str) -> str:
    return lemma.replace("-", "_").replace(".", "_")


def replay_decls() -> set[str]:
    text = VERIFY_SH.read_text()
    block = text.split("REPLAY_DECLS=(", 1)[1].split("\n)", 1)[0]
    return {line.strip() for line in block.splitlines() if line.strip().startswith("Kiseki.")}


def tagged_scenarios() -> dict[str, list[str]]:
    """lemma ID -> runnable scenarios tagged `@lemma:<ID>`."""
    out: dict[str, list[str]] = {}
    for f in sorted(FEATURES.glob("*.feature")):
        feature_tags: set[str] = set()
        pending: set[str] = set()
        seen_feature = False
        for n, line in enumerate(f.read_text().splitlines(), 1):
            s = line.strip()
            if s.startswith("@"):
                pending |= set(s.split())
            elif s.startswith("Feature:"):
                feature_tags, pending, seen_feature = pending, set(), True
            elif seen_feature and re.match(r"(Scenario|Scenario Outline|Example):", s):
                tags = feature_tags | pending
                pending = set()
                if tags & {"@deferred-feature", "@e2e-deferred"}:
                    continue
                for t in tags:
                    if t.startswith("@lemma:"):
                        out.setdefault(t[len("@lemma:"):], []).append(f"{f.name}:{n}")
            elif s and not s.startswith("#"):
                pending = set() if not s.startswith("@") else pending
    return out


def bridge_units(decl: str) -> set[str]:
    """Units whose predicates the bridge's module restates
    (`-- kernel-bridge-sync: <unit> <Name>` markers)."""
    parts = decl.split(".")
    if len(parts) < 2:
        return set()
    f = ROOT / "verification" / "theorem" / f"{parts[-2]}.lean"
    if not f.is_file():
        return set()
    return set(re.findall(r"^-- kernel-bridge-sync: (\S+) ", f.read_text(), re.M))


def parse_table() -> list[list[str]]:
    text = MAP.read_text()
    if BEGIN not in text or END not in text:
        raise SystemExit(f"lemma-obligations: markers not found in {MAP.relative_to(ROOT)}")
    body = text.split(BEGIN, 1)[1].split(END, 1)[0]
    rows = []
    for line in body.splitlines():
        if not line.startswith("| ") or set(line.replace("|", "").strip()) <= {"-", " "}:
            continue
        cells = [c.strip() for c in line.strip().strip("|").split("|")]
        if cells[0] == "lemma":
            continue
        rows.append(cells)
    return rows


# A caller-evidence citation: `path.rs::name`, and after it, where the call or
# statement inside matters, ‹the text›.
# A path has a `/` or a `.`, so `ReadSurface::Posix` in the text is none.
CITE = re.compile(r"`([^`\s:]*[/.][^`\s:]*)::(\w+)`(?:\s*‹([^›]*)›)?")
LINE_NUMBER = re.compile(r"[\w/.-]+\.\w+(?:::\w+)?:\d+|(?<![\w:]):\d+|\blines? \d+")
# Comments and literals, so that a brace or a call in one is not taken for code.
COMMENT_OR_LITERAL = re.compile(
    r"""(?P<comment>//[^\n]*|/\*.*?\*/)"""
    r"""|b?r(?P<hashes>\#*)".*?"(?P=hashes)"""
    r"""|b?"(?:\\.|[^"\\])*\""""
    r"""|b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.)|[^\\'\n])'""",
    re.S,
)
KINDS = r"fn|struct|enum|union|trait|type|const|static|mod"


def blank(text: str) -> str:
    return re.sub(r"[^\n]", " ", text)


@functools.lru_cache(maxsize=None)
def layers(src: str) -> tuple[str, str, set[int]]:
    """`src` without its comments, without its literals too, and the numbers of
    its lines of test code. The three have their lines in the same places."""
    kc = load_once("kernel_coverage", "kernel-coverage.py")
    code = COMMENT_OR_LITERAL.sub(lambda m: blank(m[0]) if m["comment"] else m[0], src)
    skeleton = COMMENT_OR_LITERAL.sub(lambda m: blank(m[0]), src)
    return code, skeleton, kc._test_lines(src.splitlines())


def bodies(src: str, name: str) -> list[str]:
    """The text of each production definition of `name` in Rust source `src`,
    without its comments: what is between its braces, or for a declaration
    without any, the declaration. Definitions in test code do not count."""
    balanced = load_once("self_witnessing", "self-witnessing-steps.py").balanced
    code, skeleton, tests = layers(src)
    out = []
    for m in re.finditer(rf"\b(?:{KINDS})\s+{re.escape(name)}\b", skeleton):
        if skeleton.count("\n", 0, m.start()) + 1 in tests:
            continue
        depth, end = 0, m.end()
        while end < len(skeleton) and (depth or skeleton[end] not in "{;"):
            depth += {"(": 1, "[": 1, ")": -1, "]": -1}.get(skeleton[end], 0)
            end += 1
        if skeleton[end : end + 1] == "{":
            out.append(code[end + 1 : end + 1 + len(balanced(skeleton, end))])
        else:
            out.append(code[m.start() : end])
    return out


def squeeze(text: str) -> str:
    """`text` without the whitespace that a line break by rustfmt can change."""
    return re.sub(r"\s*([^\w\s])\s*", r"\1", " ".join(text.split()))


def holds(body: str, text: str) -> bool:
    want = squeeze(text)
    start = r"(?<!\w)" if want[:1].isidentifier() else ""
    end = r"(?!\w)" if want[-1:].isalnum() or want[-1:] == "_" else ""
    return bool(want) and bool(re.search(start + re.escape(want) + end, squeeze(body)))


def evidence_problems(caller: str, source) -> list[str]:
    """What is wrong with a row's caller evidence. `source` gives the text of
    a file in the repository, or None if there is no such file."""
    cited, rest = list(CITE.finditer(caller)), CITE.sub(" ", caller)
    out = [f"caller evidence cites a line number, `{m}`; cite `path::function` ‹text›"
           for m in LINE_NUMBER.findall(rest)]
    if not cited:
        out.append("caller evidence cites no `path::function`")
    for m in cited:
        path, name, text = m.groups()
        if "/tests/" in path:
            out.append(f"caller evidence cites {path}, which is test code")
            continue
        src = source(path)
        if src is None:
            out.append(f"caller evidence cites {path}, which does not exist")
            continue
        found = bodies(src, name)
        if not found:
            out.append(f"caller evidence cites {name}, which {path} does not define outside tests")
        elif text is not None and not any(holds(b, text) for b in found):
            out.append(f"caller evidence cites ‹{text}›, which is not in {path}::{name}")
    for text in re.findall(r"‹[^›]*›?|›", rest):
        out.append(f"caller evidence has {text} with no `path::function` before it")
    for path in re.findall(r"`([^`\s]*/[^`\s]*\.\w+)(?:::[^`]*)?`", rest):
        if path.endswith(".rs"):
            out.append(f"caller evidence names {path} and no function in it")
        elif source(path) is None:
            out.append(f"caller evidence cites {path}, which does not exist")
    return out


def source_of(path: str) -> str | None:
    f = ROOT / path
    return f.read_text(errors="replace") if f.is_file() else None


PLANTED = """
// fn commented() { call(a); }
fn caller(x: [u8; 2]) -> bool {
    // elsewhere(x)
    let brace = "}"; let c = '{';
    if x {
        decide(
            first, second.third(),
        )
    }
    last(x)
}
impl A { fn twice(&self) { one(); } }
impl B { fn twice(&self) { two(); } }
trait T { fn declared(&self, e: Envelope) -> bool; }
const LIMIT: u64 = 7;
fn after() { elsewhere(x) }
#[cfg(test)]
mod tests {
    fn tested() { decide(first); }
}
"""


def self_test() -> int:
    source = {"a/b.rs": PLANTED, "a/tests/c.rs": "fn f() {}", "v/gate.py": ""}.get
    fires = [
        ("a line number", "the call (`a/b.rs::caller`, `a/b.rs:12`)", "a line number, `a/b.rs:12`"),
        ("a bare line number", "the call (`a/b.rs::caller`, `:12`)", "a line number, `:12`"),
        ("a line in words", "the call (`a/b.rs::caller`, line 12)", "a line number, `line 12`"),
        ("a line after a function", "`a/b.rs::caller` and `a/b.rs::caller:12`", "a line number"),
        ("no citation", "the server calls it", "cites no `path::function`"),
        ("a file that is gone", "`a/gone.rs::caller`", "a/gone.rs, which does not exist"),
        ("a path without its directory", "`b.rs::caller`", "b.rs, which does not exist"),
        ("a function that is gone", "`a/b.rs::gone`", "gone, which a/b.rs does not define"),
        ("a function that is only in a comment", "`a/b.rs::commented`", "does not define"),
        ("a function of the unit tests", "`a/b.rs::tested`", "outside tests"),
        ("a file of tests", "`a/tests/c.rs::f`", "which is test code"),
        ("a text that is gone", "`a/b.rs::caller` ‹gone(x)›", "‹gone(x)›, which is not in"),
        ("a text of another function", "`a/b.rs::caller` ‹two()›", "‹two()›, which is not in"),
        ("a text after the function, past a brace in a literal", "`a/b.rs::twice` ‹last(x)›", "which is not in"),
        ("a text that is only in a comment", "`a/b.rs::caller` ‹elsewhere(x)›", "which is not in"),
        ("a part of a word", "`a/b.rs::caller` ‹cide(first›", "which is not in"),
        ("a text without a function", "`a/b.rs::caller`, and ‹last(x)›", "with no `path::function` before it"),
        ("an empty text", "`a/b.rs::caller` ‹›", "which is not in"),
        ("a file without a function", "`a/b.rs::caller` in `a/b.rs`", "a/b.rs and no function in it"),
        ("another file that is gone", "`a/b.rs::caller`, `v/gone.py`", "v/gone.py, which does not exist"),
    ]
    holds_good = [
        "`a/b.rs::caller` ‹decide(first, second.third(),)›",
        "`a/b.rs::caller` ‹last(x)›, for `Surface::Posix` (D41 step 4, 2d-3c)",
        "`a/b.rs::twice` ‹one()› and `a/b.rs::twice` ‹two()›",
        "`a/b.rs::declared` ‹e: Envelope› and `a/b.rs::LIMIT`; `v/gate.py` holds the list",
    ]
    failed = 0
    for what, caller, said in fires:
        if not any(said in p for p in evidence_problems(caller, source)):
            failed += 1
            print(f"self-test FAIL: {what} was not reported")
    for caller in holds_good:
        for p in evidence_problems(caller, source):
            failed += 1
            print(f"self-test FAIL: {caller}: {p}")
    print(f"self-test: {len(fires) + len(holds_good) - failed} of {len(fires) + len(holds_good)} "
          f"rules fire or pass as they should")
    return 1 if failed else 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return self_test()
    lemmas = safety_lemmas()
    claims = unit_claims()
    decls = replay_decls()
    tags = tagged_scenarios()
    errors: list[str] = []
    seen: set[str] = set()
    tally = {v: 0 for v in VERDICTS}

    for cells in parse_table():
        if len(cells) != 9:
            errors.append(f"row `{cells[0]}`: {len(cells)} cells, want 9")
            continue
        lemma, clause, point, unit, bridge, caller, mutant, verdict, notes = cells
        lemma = lemma.strip("`")
        if lemma in seen:
            errors.append(f"{lemma}: two rows")
        seen.add(lemma)
        if lemma not in lemmas:
            errors.append(f"{lemma}: not a safety lemma in theorem.md section 5")
            continue
        if clause != lemmas[lemma]:
            errors.append(f"{lemma}: clause column says {clause}, section 5 says {lemmas[lemma]}")

        if point != NONE:
            for entry in point.split("; "):
                m = re.fullmatch(r"`([^`]+)::([A-Za-z_][A-Za-z0-9_]*)`", entry.strip())
                if not m:
                    errors.append(f"{lemma}: enforcement point `{entry}` is not `path::symbol`")
                    continue
                path = ROOT / m.group(1)
                if not path.is_file():
                    errors.append(f"{lemma}: enforcement point file {m.group(1)} does not exist")
                elif not re.search(rf"\b{re.escape(m.group(2))}\b", path.read_text(errors="replace")):
                    errors.append(f"{lemma}: symbol {m.group(2)} does not occur in {m.group(1)}")
        if unit != NONE:
            for u in (x.strip().strip("`") for x in unit.split(",")):
                if not (ROOT / "verification" / u).is_dir():
                    errors.append(f"{lemma}: Anneal unit {u} does not exist")
                elif lemma not in claims.get(u, set()):
                    errors.append(f"{lemma}: Anneal unit {u}'s README row does not claim it")
        if bridge != NONE:
            units = {x.strip().strip("`") for x in unit.split(",")} if unit != NONE else set()
            for b in (x.strip().strip("`") for x in bridge.split(",")):
                if not any(d == b or d.endswith("." + b) for d in decls):
                    errors.append(f"{lemma}: bridge {b} is not in REPLAY_DECLS")
                # A bridge is evidence for this row only if it is about this
                # row's kernel: its module restates a predicate of one of the
                # row's units (the marker kernel-bridge-sync binds in Lean).
                elif units and not (bridge_units(b) & units):
                    errors.append(f"{lemma}: bridge {b} restates no predicate of {sorted(units)}")
        if caller != NONE:
            errors += [f"{lemma}: {p}" for p in evidence_problems(caller, source_of)]
        if mutant != NONE:
            if not re.fullmatch(r"(killed|survived) \(\d{4}-\d{2}-\d{2}\)", mutant):
                errors.append(f"{lemma}: mutant `{mutant}` is not `killed|survived (YYYY-MM-DD)`")
            patch = MUTANTS / f"{lemma}.patch"
            if not patch.is_file():
                errors.append(f"{lemma}: mutant recorded but verification/mutants/{lemma}.patch is missing")
            elif subprocess.run(
                ["git", "apply", "--check", str(patch)],
                cwd=ROOT,
                capture_output=True,
            ).returncode != 0:
                errors.append(
                    f"{lemma}: verification/mutants/{lemma}.patch no longer applies; "
                    "regenerate it and re-run its killer"
                )

        if verdict not in VERDICTS:
            errors.append(f"{lemma}: verdict `{verdict}` is not one of {VERDICTS}")
            continue
        tally[verdict] += 1
        need = []
        if verdict == "UNBUILT" and not re.search(r"#\d+", notes):
            need.append("an issue in notes")
        if verdict == "PROVEN-ONLY" and unit == NONE and bridge == NONE:
            need.append("an Anneal unit or a bridge")
        if verdict in ("WIRED", "ENFORCED"):
            if point == NONE:
                need.append("an enforcement point")
            if caller == NONE:
                need.append("caller evidence")
        if verdict == "ENFORCED":
            if unit == NONE:
                need.append("an Anneal unit")
            if bridge == NONE:
                need.append("a kernel => lemma bridge")
            if not tags.get(lemma):
                need.append("a runnable scenario tagged @lemma:" + lemma)
            if not mutant.startswith("killed"):
                need.append("a killed mutant")
            # 2026-12-21: a proof is evidence for the shipped code only if
            # the shipped code calls *this lemma's* proven function. The
            # enforcement point must cite a kernel function `fn` of a claimed
            # unit such that all of these hold (adversary review of #501):
            #  - `fn` is a `pub fn` defined in the unit's source (not any word
            #    in the file);
            #  - the unit's Spec.lean contract for `fn` names a `Satisfies*`
            #    predicate that one of the row's bridges depends on, and that
            #    bridge is this lemma's (its name carries the lemma ID), so
            #    another lemma's predicate from the same kernel does not count;
            #  - the row also cites a function that kernel-coverage finds
            #    calling `fn` directly, so the cited call site is the shipped
            #    one, not a same-named function elsewhere.
            units = {x.strip().strip("`") for x in unit.split(",")} if unit != NONE else set()
            bridges = [x.strip().strip("`") for x in bridge.split(",")] if bridge != NONE else []
            token = lemma_token(lemma)
            own = [
                d
                for b in bridges
                for d in decls
                if (d == b or d.endswith("." + b))
                and re.search(rf"\b(?:bridge_)?{re.escape(token)}(?![0-9A-Za-z])", d.split(".")[-1])
            ]
            if bridges and not own:
                need.append(f"a bridge whose name carries {token}")
            cited = [
                m.groups()
                for e in (point.split("; ") if point != NONE else [])
                if (m := re.fullmatch(r"`([^`]+)::([A-Za-z_][A-Za-z0-9_]*)`", e.strip()))
            ]
            cited_names = {f"{p}::{f}" for p, f in cited}
            bound = False
            for u in sorted(units):
                kfiles = unit_kernel_files(u)
                kc = load("kernel_coverage", "kernel-coverage.py")
                for p, f in cited:
                    kp = (ROOT / p).resolve()
                    if kp not in kfiles or f not in kc.PUB_FN.findall(kp.read_text(errors="replace")):
                        continue
                    if not any(bridge_reaches(d, contract_predicates(u, f)) for d in own):
                        continue
                    if live_referrers(kp, f) & cited_names:
                        bound = True
            if not bound:
                need.append(
                    "an enforcement point citing a kernel `pub fn` whose contract this "
                    "lemma's bridge depends on, together with its direct production caller"
                )
        if verdict == "WIRED" and not mutant.startswith("killed"):
            # 2026-12-21: WIRED needs a falsifier, not only a call site.
            need.append("a killed mutant")
        if need:
            errors.append(f"{lemma}: verdict {verdict} lacks " + ", ".join(need))

    for lemma in sorted(set(lemmas) - seen):
        errors.append(f"{lemma}: safety lemma with no obligation row")
    for t in sorted(set(tags) - set(lemmas)):
        errors.append(f"@lemma:{t} tags a scenario, but {t} is not a safety lemma")

    if errors:
        print("lemma-obligations: FAIL", file=sys.stderr)
        for e in errors:
            print(f"  - {e}", file=sys.stderr)
        return 1
    summary = ", ".join(f"{tally[v]} {v}" for v in VERDICTS)
    print(f"lemma-obligations: OK — {len(seen)} safety lemmas; {summary}; "
          f"{sum(1 for l in lemmas if tags.get(l))} with a tagged scenario")
    return 0


if __name__ == "__main__":
    sys.exit(main())
