#!/usr/bin/env python3
"""Gate: specs/theorem.md section 5 (the lemma index) agrees with the proofs.

The safety rows T, O, D, R, I, N, A are derived from
verification/theorem/TheoremDerivation.lean and TheoremNDerivation.lean: an
ID's role is a clause whose proof takes the ID's lemma as a hypothesis
(Phase 23, rule 4). clause_A_adm, (A)'s pi_adm line, counts as clause A. The Lean
build already rejects an unused hypothesis; this gate checks the other
direction -- that the table says what the signatures say.

Fails when:
  * an invariant in specs/invariants.md has no role, or more than one, or
    the table names an ID the catalogue does not define;
  * a row's count, or the section-5 totals line, disagrees with the table;
  * an ID in a safety row is not a hypothesis of that clause's proof;
  * a hypothesis of a clause's proof is an ID whose row is not one of the
    clauses that take it;
  * a rho entry X->Y names a Y that no clause's proof takes;
  * TheoremLemmas.lean's docstrings have drifted from invariants.md
    (delegated to gen_lemmas.py --check).

The P, C and Pi rows are not derived and are only checked for partition
and counts.
"""
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
THEOREM = ROOT / "specs" / "theorem.md"
INVARIANTS = ROOT / "specs" / "invariants.md"
THDIR = ROOT / "verification" / "theorem"
# (lemma file, derivation file, the binder's type)
SOURCES = [
    (THDIR / "TheoremLemmas.lean", THDIR / "TheoremDerivation.lean", "E", "Exec"),
    (THDIR / "TheoremNLemmas.lean", THDIR / "TheoremNDerivation.lean", "S", "SecExec"),
    (THDIR / "TheoremZLemmas.lean", THDIR / "TheoremZDerivation.lean", "X", "AccExec"),
]
# Hypotheses a clause may take that are assumptions, not lemmas.
ASSUMPTIONS = {"AxCsym"}

SAFETY = ["T", "O", "D", "R", "I", "N", "A", "Z"]
ID = r"I-[A-Za-z]+(?:-[A-Za-z]+)?-?[0-9]*[a-z]?(?:\.[0-9]+)?"


def fail(msgs):
    for m in msgs:
        print(f"lemma-index: FAIL — {m}")
    sys.exit(1)


def catalogue():
    ids = []
    for line in INVARIANTS.read_text().splitlines():
        m = re.match(r"^\| *(I-[A-Za-z0-9.-]+) *\|", line)
        if m:
            ids.append(m.group(1))
    return ids


def table():
    text = THEOREM.read_text()
    sec = text.split("<!-- lemma-index:begin -->")[1].split("<!-- lemma-index:end -->")[0]
    rows = {}
    for line in sec.splitlines():
        m = re.match(r"^\| \*\*(.+?)\*\* \| (.*) \| (\d+) \|$", line)
        if m:
            entries = [e.strip() for e in m.group(2).split(",") if e.strip()]
            rows[m.group(1)] = (entries, int(m.group(3)))
    return text, rows


def lemma_names():
    """Lean lemma name -> invariant ID, from the generated docstrings."""
    names = {}
    for lemmas, _, var, typ in SOURCES:
        text = lemmas.read_text()
        pat = r"/-- \*\*(" + ID + r")\*\*:.*?-/\ndef (\w+) \(" + var + " : " + typ + r"\)"
        for m in re.finditer(pat, text, re.S):
            names[m.group(2)] = m.group(1)
    return names


def clause_hypotheses(names):
    """Clause letter -> set of IDs its proof takes as hypotheses."""
    used = {}
    for _, derivation, var, _ in SOURCES:
        text = derivation.read_text()
        pat = r"^theorem clause_([TODRIANZ](?:_adm)?) (.*?) : \1 " + var + " :="
        for m in re.finditer(pat, text, re.S | re.M):
            clause = m.group(1).split("_")[0]
            hyps = re.findall(r"\(\w+ : (\w+) " + var + r"\)", m.group(2))
            ids = set()
            for h in hyps:
                if h in ASSUMPTIONS:
                    continue
                if h not in names:
                    fail([f"clause_{m.group(1)} takes `{h}`, which is not a generated lemma"])
                ids.add(names[h])
            used.setdefault(clause, set()).update(ids)
    missing = [c for c in SAFETY if c not in used]
    if missing:
        fail([f"no `theorem clause_{c}` found in the derivation files" for c in missing])
    return used


def main():
    errors = []
    ids = catalogue()
    known = set(ids)
    text, rows = table()

    # Partition.
    role_of = {}
    for role, (entries, count) in rows.items():
        if len(entries) != count:
            errors.append(f"row {role}: count column says {count}, table lists {len(entries)}")
        for e in entries:
            iid = e.split("→")[0].strip() if role == "ρ" else e
            if iid not in known:
                errors.append(f"row {role}: {iid} is not defined in invariants.md")
            if iid in role_of:
                errors.append(f"{iid} has two roles: {role_of[iid]} and {role}")
            role_of[iid] = role
    for iid in ids:
        if iid not in role_of:
            errors.append(f"{iid} has no role in the section-5 table")

    # Totals line.
    n = {r: len(rows.get(r, ([], 0))[0]) for r in rows}
    safety = sum(n.get(r, 0) for r in SAFETY)
    m = re.search(r"\*\*(\d+) safety lemmas.*?(\d+) progress\s+lemmas, (\d+) corollaries, "
                  r"(\d+) refinements, (\d+) obligations — (\d+)\.\*\*", text, re.S)
    if not m:
        errors.append("section-5 totals line not found or not in the expected form")
    else:
        want = (safety, n.get("P", 0), n.get("C", 0), n.get("ρ", 0), n.get("Π", 0), len(ids))
        got = tuple(int(x) for x in m.groups())
        if got != want:
            errors.append(f"totals line says {got}, table gives {want} "
                          "(safety, progress, corollaries, refinements, obligations, total)")

    # Derivation.
    names = lemma_names()
    used = clause_hypotheses(names)
    users = {}
    for clause, hs in used.items():
        for h in hs:
            users.setdefault(h, set()).add(clause)
    for clause in SAFETY:
        for iid in rows.get(clause, ([], 0))[0]:
            if iid not in used[clause]:
                errors.append(f"{iid} is in row {clause} but clause_{clause}'s proof does not take it")
    for h, clauses in sorted(users.items()):
        if role_of.get(h) not in clauses:
            errors.append(f"{h} is taken by clause(s) {sorted(clauses)} but its row is "
                          f"{role_of.get(h)}")
    for e in rows.get("ρ", ([], 0))[0]:
        if "→" not in e:
            errors.append(f"ρ entry `{e}` does not name the lemma it refines (X→Y)")
            continue
        target = e.split("→")[1].strip()
        if target not in users:
            errors.append(f"ρ entry `{e}`: {target} is not a lemma any clause's proof takes")

    # Docstrings.
    gen = subprocess.run([sys.executable, str(ROOT / "verification" / "theorem" / "gen_lemmas.py"),
                          "--check"], capture_output=True, text=True)
    if gen.returncode != 0:
        errors.append((gen.stdout + gen.stderr).strip())

    if errors:
        fail(errors)
    derived = sum(len(v) for v in used.values())
    print(f"lemma-index: OK — {len(ids)} invariants, one role each; "
          f"{len(users)} lemmas derive (T)(O)(D)(R)(I)(N)(A)(Z) ({derived} clause uses); "
          f"{n.get('ρ', 0)} refinements name a used lemma")


if __name__ == "__main__":
    main()
