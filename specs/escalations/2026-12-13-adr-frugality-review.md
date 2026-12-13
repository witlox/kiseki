# Do the five ADRs written in the last two days earn their keep?

**Date**: 2026-12-13
**Raised by**: the user — *"you keep creating new ADRs, don't we have
enough already? be a bit more frugal here? otherwise we end up in the
woods?"*
**Severity**: MEDIUM — two ADRs re-decide what an `Accepted` ADR already
decided
**Status**: **resolved** — ADR-052 and ADR-053 deleted 2026-12-13; their
non-duplicate content moved into amendments to ADR-009 and ADR-035.

---

## The test

One question per ADR: **does the `Accepted` ADR that owns this subject
already decide it?**

Not "is this well written" — all five have real Alternatives sections and
cross-reference prior ADRs. Not "is the work needed" — it is, in all five
cases. Only: *was the decision already taken somewhere, by someone, and
written down?*

That test is the right one because it is the one I had just failed, twice
in an hour, on `should_refuse_skew_writes` — see
`2026-12-13-i-t6-clock-quality-is-asserted-never-measured.md` §5a. Having
found code with no invariant behind it, I proposed a new ADR without
checking whether an ADR already existed. Two did.

## The five

| ADR | Lines | Status | Verdict |
|---|---|---|---|
| **051** chunk → namespace attribution | 135 | Proposed | **earns it** |
| **050** device lifecycle and safe removal | 129 | Proposed | **earns it**, with a caveat |
| **057** audit emission and alerting seam | 457 | Accepted rev 2 | **earns it on the emission half** |
| **052** audit log as delta-GC consumer | 135 | Proposed | **does not** — ADR-009 §29-33 |
| **053** drain execution and learner catch-up | 160 | Proposed | **does not** — ADR-035 §164-188 |

### 051 — earns it

**ADR-010 "Retention Hold Enforcement Before Crypto-Shred"** (`Accepted`)
is the owner. Its §3 says: *"If holds exist: crypto-shred proceeds (KEK
destroyed, data unreadable) but **physical GC is blocked** (correct
behavior)."*

It asserts the outcome and specifies **no mechanism**. Nothing in ADR-010
says how GC determines that a given chunk belongs to a held namespace.
That is exactly ADR-051's content, and the gap is real rather than
rhetorical: ADR-044's convergent encryption means one chunk may be
referenced from several namespaces, so "the chunk's namespace" is not even
well-defined. ADR-051 works that through, and its pull-check-versus-push-
fan-out alternative is a genuine decision with a wrong answer available —
a push fan-out covers only chunks existing when the hold was set, which is
**silently incorrect** legal-hold semantics.

**But ADR-051 does not cite ADR-010 anywhere.** It cites ADR-028 (external
KMS), ADR-040 and ADR-044. Citing the KMS ADR and not the retention-hold
ADR is a defect: a reader of 051 cannot tell that 010 exists, and a reader
of 010 sees "physical GC is blocked" and concludes it is handled.

**Action**: keep. Add the ADR-010 citation and state plainly that 051
supplies the mechanism 010 asserts.

### 050 — earns it, with a caveat

**ADR-049 "Cluster-side device inventory + per-tier metadata placement"**
is the nearest owner and defines `DeviceEntry` (`:197`). But 049 is about
*discovery, tiering and placement* — routing a fjall store to an NVMe
device. It has **no lifecycle state machine**: no `Draining`, no
`Removed`, no safe-removal gate. ADR-035 is *node* lifecycle, not *device*
lifecycle. So 050 is genuinely new ground.

**Caveat, and it is structural**: ADR-050 builds on ADR-049, which has
been `Proposed` since 2026-06-02 and is unimplemented. Stacking a
`Proposed` ADR on a `Proposed` ADR means neither has been reviewed against
a shipped reality. **A second correction to this review — and the plan was right, it just went
stale.** An earlier revision of this file repeated the plan's
duplicate-ADR-049 hazard as still live, then over-corrected to claim it had
never existed. Both are wrong.

The duplicate **was** real, and was **resolved on 2026-12-12** by commit
`89da90d`, *"docs: resolve the duplicate ADR-049 and ADR-040's unexpanded
placeholder"*. The survey now lives at
`specs/implementation/adr-049-bdd-impact-survey.md` and says so in its own
header: *"Relocated 2026-12-12 … This is a survey, not a decision record —
it has no `## Decision`"*. `specs/architecture/adr/` holds 52 files with 52
distinct numbers and no duplicates.

What made it look unresolved: a **stale gitignored worktree**,
`.claude/worktrees/wf_a92b06f0-088-1/` (`.gitignore:78`) — a June 11
snapshot, 21 MB, with a broken `.git` pointer — still contained the
pre-relocation copy at the old path. Of its 1 121 files, that was the
**only one** absent from the repo, and it is the 158-line predecessor of
the tracked 169-line version. Searches that do not exclude gitignored
paths read it as a second ADR-049. The worktree has been deleted.

So: the plan was accurate when written on 2026-12-11 and stale one day
later. **Nothing blocks 20a on numbering**; strike that item from the plan.
The lesson is narrower than "the plan was wrong" — it is that a six-month
-old worktree inside the repo silently falsifies any search that walks it,
which is worth more than the one finding it produced here.

**Action**: keep. Strike the duplicate-049 item from the plan. Decide
whether ADR-049 is still the intended design before building on it, since
it has been `Proposed` and unimplemented since 2026-06-02.

### 057 — earns it on the emission half; §5 should cite ADR-018

Holding my own ADR to the same test.

**Emission half — earns it.** No ADR specifies which audit events are
emitted or where. ADR-009 is sharding and GC: grepping it for
`emit|event type|AuditEvent|enforcement point` returns **nothing**.
ADR-015 "Observability Contract" covers metrics, tracing and structured
logging, and has no audit-emission section. Genuinely unowned ground.

**Alerting half — partially duplicated.** ADR-057 §5 derives two alert
audiences, `Cluster` and `Tenant(OrgId)`. **ADR-018 "Runtime Integrity
Monitor" §25 already decided exactly that**: *"**Alert**: cluster admin +
affected tenant admin(s) immediately."* I re-derived a settled decision
and presented it as new. ADR-015 has no alerting section, so the
*delivery seam* is still unowned — but the audience split is not mine.

**Action**: keep. Amend §5 to cite ADR-018:25 as the precedent for the two
audiences, and scope §5's novelty to the delivery seam only.

### Citation defects, with one correction to this review

- **ADR-051** cites ADR-028 (external KMS), ADR-040 and ADR-044 — but not
  **ADR-010**, the `Accepted` ADR that owns retention holds.
- **ADR-057 §5** re-derives the two alert audiences **ADR-018:25 already
  decided**.
- **ADR-052** cites ADR-021, ADR-033/034 and ADR-040 — not ADR-009.
- **ADR-053 did cite its owner, and an earlier revision of this file said
  it did not.** Its Context line reads *"ADR-035 (node drain protocol —
  **this ADR implements its §3**)"*. That is not a citation defect; it is
  a self-description as an implementation plan, which strengthens the
  deletion rather than weakening it. The claim that "052 and 053 cite
  neither owner" was true of 052 only, and is corrected here rather than
  removed.

### 052 — does not earn it

**ADR-009 "Audit Log Sharding and GC"** (`Accepted`) has a section headed
**"GC interaction with delta GC (I-L4)"** at `:29`, which decides:

> - Each tenant audit shard tracks its own **watermark per data shard**
> - **Delta GC checks** the relevant tenant audit shard's watermark
> - A stalled tenant audit shard blocks delta GC only for that tenant's …

and at `:43` a **"GC safety valve and backpressure"** section with the
24-hour threshold and the throttle-instead-of-proceed mode — which is
I-A5.

ADR-052 is titled *"Make the audit log a delta-log consumer so it gates GC
(I-A4)"*. That is ADR-009 §29-33, restated.

The clinching detail: **ADR-052's own open question — "Per-shard or global
audit watermark?" — is already answered at ADR-009:31**, "its own
watermark per data shard". The ADR asks a question its uncited predecessor
settled.

ADR-052 does contain one thing ADR-009 does not: the "is the consumer
registered at all" conjunct, which Phase 19d handles by appending
`audit_consumer_is_registered`. That is one paragraph, not a document.

**Action**: **delete.** The registered-consumer point moved to **ADR-009
Amendment (2026-12-13)**. Phase 20c keeps its implementation scope
unchanged — the work is needed; the document is not.

### 053 — does not earn it

**ADR-035 is titled "Node Lifecycle and Drain Protocol"** and is
`Accepted`. It already contains, at `:164-188`, the step-by-step voter
replacement algorithm — compute `remaining_voters = voters - {target}`,
check placement eligibility per shard, tie-break on lowest NodeId. At
`:115` it specifies *"Raft log catch-up from leader (snapshot if too far
behind)"*. At `:78` it defines the `Draining → Evicted` transition as
*"Automatic: all voter replacements complete"*.

ADR-053's Decision has five numbered items. Measured against that:

| ADR-053 item | What it is |
|---|---|
| 1. add `replication_progress` to `RaftMembershipAdapter` | a trait method addition |
| 2. "a production adapter lands in `kiseki-raft`, **as the module doc already promises**" | implementation |
| 3. poll the predicate before `replace_voter` | implementing ADR-035:164-188's gate |
| 4. the HTTP endpoint calls `execute_drain` | wiring |
| 5. fix the two self-driving BDD scenarios | test hygiene |

**None is an architectural decision.** Item 1 is the closest, and its own
open question — "on the membership adapter, or a separate trait?" — was
answered "on the adapter, keeps the dependency surface to one trait",
which is a one-line call inside an existing interface.

**Action**: **delete.** The two genuinely new points — the catch-up
timeout **aborts** rather than promoting, and `replication_progress` on
the adapter — moved to **ADR-035 Amendment (2026-12-13)**. Phase 20d
keeps its implementation scope unchanged.

## The pattern, which is the actual finding

Three instances today, same shape:

| Found | My reflex | Already specified in |
|---|---|---|
| `should_refuse_skew_writes` orphaned | "needs an ADR" | ADR-035:87 + ADR-047:94 |
| audit does not gate delta GC | ADR-052 | ADR-009:29-33 |
| drain records intent but does not execute | ADR-053 | ADR-035:164-188 |

This programme's thesis is that **Specified**, **Proven** and **Enforced**
are three different states. The corollary I kept missing is the one that
cuts the other way: **finding that something is not enforced tells you
nothing about whether it is specified.** I treated "no live caller" and
"no invariant row" as evidence of an absent decision, when in all three
cases the decision was taken — in some cases years earlier — and simply
never implemented.

Worse, the search I did reach for was `specs/invariants.md`. The invariant
index and the ADR set are **not the same corpus**. A rule can be fully
decided in an ADR and absent from the invariant list, which is exactly the
I-T6 situation: ADR-047 §94 fences a skewed node from ingress, and no
invariant says so.

**So the rule, and it costs two greps:** before writing an ADR for
behaviour found unenforced, grep the ADR *titles* for the subject and read
the nearest match's Decision. In all three cases above the owning ADR was
findable by its title alone — "Retention Hold Enforcement", "Audit Log
Sharding and GC", "Node Lifecycle and **Drain Protocol**".

## A contributing cause worth naming

ADRs 050-053 were added in a **single commit, `e3a63b9`, pushed directly
to `main` with no pull request** — one of the four such commits recorded
in `2026-12-13-proof-gates-do-not-gate.md` §5(c). Four architectural
documents, 559 lines, no review.

A reviewer asking "doesn't ADR-009 already say this?" is exactly the check
that failed, and it failed because there was no reviewer. The user's
question in this session performed that function three days late.

## The rule, decided 2026-12-13

**The earlier ADR wins.** A new ADR that would decide what an existing ADR
already decided is not written. If there is a **very clear** reason the
earlier decision should not stand, that is an **escalation**, not a
competing document — a superseding ADR is the outcome of resolving the
conflict, never the opening move.

Recorded in `.claude/roles/architect.md` under "ADR precedence", with the
two-grep title check and the Specified/Proven/Enforced corollary that
explains why the check gets skipped.

Applied to the five reviewed here: ADR-009 beats ADR-052, ADR-035 beats
ADR-053, and neither case comes close to a very-clear reason to argue —
ADR-052's own open question was already answered in ADR-009, and all five
of ADR-053's decision items are implementation of ADR-035's existing
protocol.

## What is asked

1. ~~Withdraw ADR-052 and ADR-053 in place.~~ **Done, but as deletion
   rather than withdrawal** — see "Tombstones" below. Both files removed
   from `specs/architecture/adr/` and the `docs/decisions/adr/` mirror.
2. **Done: ADR-009 and ADR-035 amended** — the registered-consumer
   fail-open gap, and the `replication_progress` query plus
   abort-on-timeout, following the existing
   `## Amendment (YYYY-MM-DD) — Title` convention used three times in
   ADR-024/ADR-049.
3. **Add the missing citations**: ADR-051 → ADR-010, ADR-057 §5 →
   ADR-018:25.
4. **Resolve the duplicate ADR-049** before 20a, per the plan's existing
   note.
5. **Phase 21's new-ADR list should get this same test before anyone
   writes them.** ADR-054 (fragment migration), ADR-055 (key-epoch
   retention window) and ADR-056 (attestation seam) are all still
   unwritten. ADR-055 in particular is adjacent to ADR-010 and ADR-028,
   and ADR-054 to ADR-035 — the two ADRs that just absorbed two
   withdrawals.

## Scope limit

Five ADRs, those added since 2026-12-11. The other 49 were not reviewed
for redundancy against each other. Nothing here claims the *work* in any
of the five is unnecessary — all five describe real gaps, and the two
withdrawals leave Phase 20c's and 20d's implementation scope untouched.

---

## Tombstones: when a non-standing ADR earns its place

The first version of this change marked ADR-052 and ADR-053 `❌ WITHDRAWN`
in place, following ADR-046's precedent. That was wrong, and the
distinction is worth keeping:

> *"if there is a conclusive decision, on why we aren't doing something, it
> earns its keep. if we 'didn't look correctly and duplicated shit', is not
> a valid reason to keep it"*

**ADR-046 earns its place** as a rejected-decision record because it holds
a conclusive negative result with evidence: W1 was built, measured flat on
local 3-node and GCP 6-node, and root-caused — openraft already
auto-batches concurrent `client_write`s, and the consensus round is ~1 ms
rather than the 30-45 ms the design assumed. That record stops the next
person re-proposing it. It is knowledge.

**ADR-052 and ADR-053 held no such thing.** They were not decisions
rejected on their merits; they were restatements written because nobody
grepped the ADR titles. Keeping them as tombstones would preserve a
research failure, not a decision — two documents whose entire content is
"see ADR-009" and "see ADR-035", padding the set that frugality is
supposed to protect.

**The rule**: a rejected or abandoned ADR stays only if it records *why we
are not doing something*, ideally with evidence. An ADR abandoned because
it duplicated an existing one is deleted, and the deletion is recorded
here — in an escalation, which is the right home for a process failure —
not as a permanent fixture of the architecture record.
