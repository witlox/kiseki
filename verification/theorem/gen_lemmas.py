#!/usr/bin/env python3
"""Generate TheoremLemmas.lean: each safety lemma the derivation uses, as a
Prop named after its invariant ID, with the invariant's row quoted verbatim
from specs/invariants.md as its docstring (Phase 23 rule 3).

The Lean bodies live here; the docstrings are never hand-copied. Run with
--check to fail when the committed file differs from what this generates
(a quoted row drifted from invariants.md)."""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
INV = ROOT / "specs" / "invariants.md"
OUT = pathlib.Path(__file__).resolve().parent / "TheoremLemmas.lean"

# (ID, Lean name, body). The body follows `def NAME (E : Exec) : Prop :=`.
LEMMAS = [
    ("I-X3", "I_X3", """∀ t s, ((E.sys t).shards s).used = true →
    ((E.sys t).shards s).cstore = ((E.sys t).shards s).kappa"""),
    ("I-V1", "I_V1", """∀ t, ∀ X ∈ (E.sys t).derived, ((E.sys t).shards X.shard).b ≤ X.w"""),
    ("I-V2", "I_V2", """(∀ t, ∀ X ∈ (E.sys t).derived,
    X.w ≤ ((E.sys t).shards X.shard).log.length ∧
    X.content = ((E.sys t).shards X.shard).viewAt X.w) ∧
  (∀ t r w v, E.label t = .read r → r.answer = .ok w v →
    w ≤ ((E.sys t).shards ((E.sys t).map r.key)).log.length ∧
    v = ((E.sys t).shards ((E.sys t).map r.key)).viewAt w r.key)"""),
    ("I-L14", "I_L14", """∀ t retire fresh map' i, E.label t = .retopo retire fresh map' i →
    fresh.length = 1 → (E.sys t).sigma = (E.sys (t + 1)).sigma"""),
    ("I-L17", "I_L17", """∀ t retire fresh map' i, E.label t = .retopo retire fresh map' i →
    retire.length = 1 → (E.sys t).sigma = (E.sys (t + 1)).sigma"""),
    ("I-L15", "I_L15", """(∀ t, (E.sys t).cpLog <+: (E.sys (t + 1)).cpLog) ∧
  (∀ t, E.cfg.maj t .cp ≤ (E.sys t).copies .cp) ∧
  (∀ t retire fresh map' i, E.label t = .retopo retire fresh map' i →
    retire.length = 1 ∨ fresh.length = 1)"""),
    ("I-L16", "I_L16", """(∀ t s, (((E.sys t).shards s).log.map Delta.idem).Nodup) ∧
  (∀ t s, E.label t = .incorporate s →
    (((E.sys (t + 1)).shards s).log.drop ((E.sys t).shards s).log.length).Pairwise
      (fun a b => a.persp ≤ b.persp)) ∧
  (∀ t s, ((E.sys t).shards s).retired = true → ((E.sys t).shards s).intents = [])"""),
    ("I-L3", "I_L3", """∀ t s, ((E.sys t).shards s).log <+: ((E.sys (t + 1)).shards s).log"""),
    ("I-L1", "I_L1", """∀ t s, ∀ r ∈ ((E.sys t).shards s).replicas, ∀ r' ∈ ((E.sys t).shards s).replicas,
    r <+: r' ∨ r' <+: r"""),
    ("I-CS1", "I_CS1", """(∀ t s d, E.ack t s d → ∃ s',
    d.idem ∈ (((E.sys (t + 1)).shards s').log ++ ((E.sys (t + 1)).shards s').intents).map
      Delta.idem) ∧
  (∀ t r w v, E.label t = .read r → r.answer = .ok w v → r.surface = .posix →
    ∀ t₀, t₀ < t → ∀ s₀ d, E.label t₀ = .ackSync s₀ d →
      (E.sys t).map d.key = (E.sys t).map r.key →
        (E.sys t).covers ((E.sys t).map r.key) w d.idem)"""),
    ("I-L2", "I_L2", """∀ t s i, i ∈ ((E.sys t).shards s).intents.map Delta.idem →
    i ∈ (((E.sys (t + 1)).shards s).log ++ ((E.sys (t + 1)).shards s).intents).map Delta.idem"""),
    ("I-L5", "I_L5", """(∀ c, ((E.sys 0).refsLive c ∨ (E.sys 0).refsIntent c) → (E.sys 0).durable c = true) ∧
  (∀ t c, ((E.sys (t + 1)).refsLive c ∨ (E.sys (t + 1)).refsIntent c) →
    ((E.sys t).refsLive c ∨ (E.sys t).refsIntent c) ∨ (E.sys (t + 1)).durable c = true)"""),
    ("I-C2", "I_C2", """∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    ¬ (E.sys t).refsCurrent c ∧ ¬ (E.sys t).refsIntent c"""),
    ("I-C2b", "I_C2b", """∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    c ∉ (E.sys t).holds"""),
    ("I-V4", "I_V4", """∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    ¬ (E.sys t).refsLive c"""),
    ("I-K6", "I_K6", """∀ t s, ∀ d ∈ ((E.sys t).shards s).log ++ ((E.sys t).shards s).intents,
    (E.sys t).tenantKey d.key.1 = .live → d.epoch ∈ (E.sys t).sysKeys"""),
    ("I-K21", "I_K21", """∀ t, E.cfg.maj t .keys ≤ (E.sys t).copies .keys"""),
    ("I-N3", "I_N3", """∀ t s, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
    E.cfg.maj t (.shard s) ≤ (E.sys t).copies (.shard s) ∧ ((E.sys t).shards s).transferable = true"""),
    ("I-V3", "I_V3", """∀ t r w v, E.label t = .read r → r.answer = .ok w v → r.surface = .posix →
    ∀ t₀, t₀ < t → ∀ s₀ d, E.label t₀ = .ackIntent s₀ d → d.client = r.client →
      (E.sys t).map d.key = (E.sys t).map r.key →
        (E.sys t).covers ((E.sys t).map r.key) w d.idem"""),
    ("I-CS2", "I_CS2", """∀ t r w v, E.label t = .read r → r.answer = .ok w v → r.surface = .object →
    ∀ i, i < ((E.sys (t - r.bound)).shards ((E.sys t).map r.key)).log.length → i < w"""),
    ("I-K9", "I_K9", """∀ t r, E.label t = .read r → r.bound ≤ r.maxAge"""),
    ("I-V5", "I_V5", """∀ t r w v, E.label t = .read r → r.answer = .ok w v → r.surface = .object →
    ∀ p, r.presented = some p → ∀ t₀, t₀ < t → ∀ s₀ d, E.ack t₀ s₀ d →
      d.client = r.client → d.persp ≤ p → (E.sys t).map d.key = (E.sys t).map r.key →
      (E.sys t).covers ((E.sys t).map r.key) w d.idem"""),
    ("I-L4", "I_L4", """∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
    (∀ X ∈ (E.sys (t + 1)).derived, X.shard = s →
        ((E.sys (t + 1)).shards s).b ≤ X.w) ∧
    (∀ p ∈ (E.sys (t + 1)).pins, p.shard = s → (E.sys (t + 1)).now < p.expiry →
        ((E.sys (t + 1)).shards s).b ≤ p.w) ∧
    ((E.sys (t + 1)).shards s).b ≤ ((E.sys (t + 1)).shards s).auditW ∧
    E.cfg.maj (t + 1) (.shard s) ≤ (E.sys (t + 1)).copies (.shard s) ∧
    ((E.sys (t + 1)).shards s).transferable = true"""),
    ("I-A1", "I_A1", """∀ t, Kept E.cfg.nodeOf (E.sys (t + 1)).horizon (E.sys t).audit (E.sys (t + 1)).audit ∧
    E.cfg.maj t .audit ≤ (E.sys t).copies .audit"""),
    ("I-A2", "I_A2", """(∀ ten (recs : List Record) r, r ∈ recs → r.tenant = ten →
    r ∈ E.cfg.tenantExport ten recs) ∧
  (∀ ten (recs : List Record) r, r ∈ E.cfg.tenantExport ten recs → r.tenant = ten)"""),
    ("I-A8", "I_A8", """A_retention E"""),
    ("I-NG7", "I_NG7", """DeferredRecorded E .dataPlane ∧ A_reads E ∧ A_first E"""),
    ("I-NG23", "I_NG23", """Recorded E .lease"""),
    ("I-A6", "I_A6", """Recorded E .tuning"""),
    ("I-T4c", "I_T4c", """Recorded E .adminPoolModification"""),
    ("I-D2", "I_D2", """Recorded E .device"""),
    ("I-N6", "I_N6", """Recorded E .node"""),
    ("I-WA8", "I_WA8", """Recorded E .advisory"""),
    ("I-A7", "I_A7", """Recorded E .keyLifecycle ∧ Recorded E .policy ∧ Recorded E .adminAccess ∧
  Recorded E .topology ∧ WindowedRecorded E .replicationBlocked"""),
]

HEADER = '''/-
  GENERATED by gen_lemmas.py — do not edit by hand.

  Phase 23b: the safety lemmas the derivation of (T)(O)(D)(R)(I)(A) uses,
  each a `Prop` over an execution, named after its invariant ID, with the
  invariant's row quoted verbatim from `specs/invariants.md`. They are
  hypotheses, never axioms: `TheoremDerivation.lean` takes each as an
  explicit argument of the clause it proves, and the unused-variable linter
  (`-DwarningAsError=true`) rejects any argument a proof does not use.

  A lemma is the row's reading in the abstract model. Where a clause line is
  temporal the lemma is the per-step fact and the derivation does the
  induction; where the line is a state predicate the lemma states it.
-/
import TheoremClauses

namespace Kiseki.Theorem

/-- Every event of class `c` is recorded, route (a), by the step that
    produces it. -/
def Recorded (E : Exec) (c : Cls) : Prop :=
  ∀ t, ∀ e ∈ E.eventsAt t, e.cls = c →
    Record.single e.id e.tenant e.cls e.time ∈ (E.sys (t + 1)).audit

/-- Routes (a) or (b) of §4 (A): `e` has its own record in `recs`, or an
    aggregate record of its class and tenant whose window contains it. -/
def InAudit (nd : Nat → Nat) (recs : List Record) (e : Event) : Prop :=
  Record.single e.id e.tenant e.cls e.time ∈ recs ∨
  ∃ fr to n, Record.aggregate e.cls e.tenant (nd e.id) fr to n ∈ recs ∧
    fr ≤ e.time ∧ e.time < to ∧ 0 < n

/-- G40b: every event of the windowed class `c` is recorded by route (a)
    or (b) from when it is owed until the horizon passes it, or its window, lost
    to a crash or not taken by `𝒜`, is named by a gap record — never for a
    tenant in backpressure mode. -/
def WindowedRecorded (E : Exec) (c : Cls) : Prop :=
  ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, e.cls = c →
    E.due e t → E.inHorizon e t →
    InAudit E.cfg.nodeOf (E.sys t).audit e ∨ E.windowLost (E.sys t).audit t₀ t e

/-- G41c (D29b): every event of the deferred class `c` has its own record
    (route (a)) from when it is owed until the horizon passes it, or its
    window, lost to a crash or not taken by `𝒜` (G48), is named by a gap
    record — never for a tenant in backpressure mode. No aggregate. -/
def DeferredRecorded (E : Exec) (c : Cls) : Prop :=
  ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, e.cls = c →
    E.due e t → E.inHorizon e t →
    Record.single e.id e.tenant e.cls e.time ∈ (E.sys t).audit ∨ E.windowLost (E.sys t).audit t₀ t e

/-- G41c: route (a) by the step after the event meets the deferred form:
    recording at once is always allowed. -/
theorem deferred_of_recorded {E : Exec} {c : Cls}
    (hkept : ∀ u, Kept E.cfg.nodeOf (E.sys (u + 1)).horizon (E.sys u).audit (E.sys (u + 1)).audit)
    (hhor : ∀ u ten c x, (E.sys u).horizon ten c x ≤ (E.sys (u + 1)).horizon ten c x)
    (h : Recorded E c) : DeferredRecorded E c :=
  fun t₀ _ ht e he hc _ hin =>
    Or.inl (kept_along hkept hhor ht (h t₀ e he hc) (single_kept hin))
'''


def rows():
    out = {}
    for line in INV.read_text().splitlines():
        m = re.match(r"^\| *(I-[A-Za-z0-9.-]+) *\| (.*) \| ([^|]*) \|$", line)
        if m:
            out[m.group(1)] = m.group(2).strip()
    return out


# (ID, Lean name, body) over the security layer. The body follows
# `def NAME (S : SecExec) : Prop :=`. Written to TheoremNLemmas.lean.
NLEMMAS = [
    ("I-K1", "I_K1", """∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .device → ∀ t,
    ConfinedP t (fun r => Conf S t r ∧ r.kind = .chunk) a.2"""),
    ("I-L7", "I_L7", """∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .device → ∀ t,
    ConfinedP t (fun r => Conf S t r ∧ r.kind ≠ .chunk) a.2"""),
    ("I-K2", "I_K2", """∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .wire → ∀ t, ConfinedP t (Conf S t) a.2"""),
    ("I-Auth1", "I_Auth1", """∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .edge → ∀ t, ConfinedP t (Conf S t) a.2"""),
    ("I-WA5", "I_WA5", """∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .telemetry → ∀ t, ConfinedP t (Conf S t) a.2"""),
    ("I-A3", "I_A3", """∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .audit → ∀ t, ConfinedP t (Conf S t) a.2"""),
    ("I-T1", "I_T1", """∀ τ P, ∀ a ∈ S.arts τ P, ∀ u, a.1 = .cache u → ∀ t, t ≠ u →
    ConfinedP t (Conf S t) a.2"""),
    ("I-CC12", "I_CC12", """∀ t id τd, S.E.label τd = .destroyKey t id → ∀ τ, τd + 1 + S.beta ≤ τ →
    ∀ P, ∀ a ∈ S.arts τ P, a.1 = .cache t → ConfinedP t (Conf S t) a.2"""),
    ("I-K10", "I_K10", """∀ τ P, ∀ a ∈ S.arts τ P, IdsOk S a.2"""),
    ("I-T3", "I_T3", """∀ τ P k t, S.base τ P k = true → k.dom = some t → S.base τ P (.kek t) = true"""),
    ("I-K4", "I_K4", """(∀ t, DerivesInDomain S.derive t) ∧ ∀ τ P, ∀ a ∈ S.arts τ P, ∀ t, KeysWrapped t a.2"""),
    ("I-K15", "I_K15", """∀ t id τd, S.E.label τd = .destroyKey t id → ∀ τ, τd + 1 + S.beta ≤ τ →
    ∀ P, S.base τ P (.kek t) = false ∧ ∀ a ∈ S.arts τ P, NoKek t a.2"""),
]

# (ID, Lean name, body) over the access layer, clause (Z). Written to
# TheoremZLemmas.lean.
ZLEMMAS = [
    ("I-Acc1", "I_Acc1", "X.identitiesVouched"),
    ("I-Acc2", "I_Acc2", "X.readsJudged X.decide"),
    ("I-Acc3", "I_Acc3", "X.changesJudged X.decide"),
    ("I-Acc4", "I_Acc4", "∀ i k R σ N, X.decide i k R σ N = X.may i k R σ N"),
    ("I-Acc5", "I_Acc5", "X.refusalsJudged X.decide"),
    ("I-Acc7", "I_Acc7", "X.listsKept"),
]

ZOUT = pathlib.Path(__file__).resolve().parent / "TheoremZLemmas.lean"
ZHEADER = '''/-
  GENERATED by gen_lemmas.py — do not edit by hand.

  The lemmas the derivation of (Z) uses. Each is a `Prop` over the access
  layer, named after its invariant ID, with the invariant's row quoted
  verbatim from `specs/invariants.md`. Like `TheoremLemmas.lean`, they are
  hypotheses, never axioms.

  `I-Acc2`, `I-Acc3` and `I-Acc5` say that the system asks its decision, of
  whom and by which prefix. `I-Acc4` says that the decision is D18's.
-/
import TheoremAccess

namespace Kiseki.Theorem
'''

NOUT = pathlib.Path(__file__).resolve().parent / "TheoremNLemmas.lean"
NHEADER = '''/-
  GENERATED by gen_lemmas.py — do not edit by hand.

  Phase 23c: the lemmas the derivation of (N) and of (A)'s `π_adm` line
  uses. Each is a `Prop` over the security layer, named after its invariant
  ID, with the invariant's row quoted verbatim from `specs/invariants.md`.
  Like `TheoremLemmas.lean`, they are hypotheses, never axioms.

  A lemma is the row's reading in the symbolic model. The rows that fix
  where plaintext may lie (`I-K1`, `I-L7`, `I-K2`, `I-Auth1`, `I-WA5`,
  `I-A3`, `I-T1`, `I-CC12`) each state it for their own location.
-/
import TheoremCrypto

namespace Kiseki.Theorem
'''


def generate_layer(header, lemmas, binder):
    r = rows()
    parts = [header]
    for iid, name, body in lemmas:
        if iid not in r:
            raise SystemExit(f"gen_lemmas: {iid} has no row in specs/invariants.md")
        text = r[iid]
        if "-/" in text or "/-" in text:
            raise SystemExit(f"gen_lemmas: {iid}'s row contains a Lean comment delimiter")
        parts.append(f"/-- **{iid}**: {text} -/\ndef {name} ({binder}) : Prop :=\n  {body}\n")
    parts.append("end Kiseki.Theorem\n")
    return "\n".join(parts)


if __name__ == "__main__":
    outs = [
        (OUT, generate_layer(HEADER, LEMMAS, "E : Exec")),
        (NOUT, generate_layer(NHEADER, NLEMMAS, "S : SecExec")),
        (ZOUT, generate_layer(ZHEADER, ZLEMMAS, "X : AccExec")),
    ]
    n = len(LEMMAS) + len(NLEMMAS) + len(ZLEMMAS)
    if "--check" in sys.argv:
        for path, text in outs:
            if not path.exists() or path.read_text() != text:
                raise SystemExit(f"gen_lemmas: {path.name} is stale against "
                                 "specs/invariants.md; run verification/theorem/gen_lemmas.py")
        print(f"gen_lemmas: OK — {n} lemmas quote their rows verbatim")
    else:
        for path, text in outs:
            path.write_text(text)
        print(f"gen_lemmas: wrote {n} lemmas")
