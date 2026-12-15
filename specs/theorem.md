# Theorem — Kiseki

**Status**: Stated 2026-12-15; amended the same day for ADR-047's intent
store (G5) and ADR-057's audit decisions (G6), and again after an
adversarial re-read found eleven defects in the statement itself
(G7–G17), and a consistency pass found nine conflicts between its own
clauses (G18–G26), and a correctness pass found four places where it
claimed more than the Confirmed specification gives (G27–G30).
Mechanized in Phase 23 (§8), which found G31–G36. The safety clauses are
proven from the lemmas; (P) is stated, not proved.
**Read after** `domain-model.md`. **Read before** `invariants.md`.

`domain-model.md` says what exists. This file says what must be true of
it, as one theorem. Everything else in `specs/` is subordinate to it:

| Layer | Role relative to the theorem |
|---|---|
| `invariants.md` | **Lemmas** (discharge a clause), **corollaries** (follow from the theorem), or **obligations** (policy that must not falsify any clause) — §5 assigns every ID exactly one role |
| `architecture/adr/` | **Constructions**: the mechanisms that discharge lemmas |
| `features/*.feature` | **Witnesses**: executions that exhibit a clause holding |
| `failure-modes.md`, `assumptions.md` | Sources of the **axioms** (§2) |

An invariant that serves no clause, corollary or obligation here is
misfiled or unnecessary. An invariant whose rule contradicts a clause is
wrong, whatever its status column says — §7 records the gaps found in
the lemmas (G1–G6), in this statement itself (G7–G17), between its
clauses (G18–G26), and against the Confirmed specification (G27–G30).

Structure: Definitions (§1) → Axioms (§2) → Theorem (§3) → Clauses (§4)
→ Lemma index (§5) → Corollaries (§6) → Gaps found and resolved (§7) →
Mechanization (§8).

---

## 1. Definitions

Notation: `u ⊑ v` — `u` is a prefix of `v`. `L[..b]` — the deltas of
`L` with sequence `< b`; `L[b..]` — those with sequence `≥ b`; `L[a..c]` — those with
`a ≤` sequence `< c`.
`fold(σ, L) = foldl apply σ L`. `□φ` — `φ` holds at every later time.
`X ≈_c Y` — the distributions `X` and `Y` are computationally
indistinguishable: no polynomial-time distinguisher has non-negligible
advantage.

| # | Object | Definition |
|---|---|---|
| D1 | Delta `δ ∈ Δ` | `(header, payload)`: header system-visible, payload tenant-encrypted (`I-L7`). `apply : State × Δ → State` is **total** — a structurally un-applyable delta applies as the identity (`I-CP6`) |
| D2 | Shard log `L_s(t) ∈ Δ*` | The **logical** log: every delta of shard `s` committed by time `t`, in sequence order — including those since pruned. Only the suffix `L_s[b..]` is physically held (D3); the pruned prefix survives as `κ` (D4). `L_s^r(t)` — the committed log as known to replica `r` |
| D2b | Intent set `I_s(t)` | The writes acknowledged on shard `s` by time `t` whose intents are durable on `min_acks` replicas but not yet incorporated into `L_s` (ADR-047 §2). **`min_acks ≥ ⌊RF_s/2⌋ + 1`**, a majority of the shard's voters: only then does an intent survive every loss F2 permits, and only then does the recovery gather's quorum overlap it (ADR-047 §4). Incorporation appends **every** intent to `L_s` in perspective-sequence order — an HLC triple, totally ordered (ADR-047 §1) — and removes it from `I_s` |
| D3 | GC boundary `b_s(t)` | The lowest sequence still retained. `L_s[b..]` is the **retained suffix** |
| D4 | **Shard base** `κ_s,b` | `fold(σ⁰_s, L_s[..b])` — the materialized state of everything below the boundary. `σ⁰_s` is the state the shard was created with: empty for a namespace's first shard, and for a shard created by a split or merge (ADR-034) the part of the system state its key range held at that moment (G32). The *composition store* is the base's current construction (ADR-040) |
| D5 | **Shard truth** `𝕋_s` | The triple `(κ_s,b , L_s[b..] , I_s)`. The **visible** shard state is `σ_s = fold(κ_s,b , L_s[b..])`; `I_s` is truth that is durable but not yet visible. A write through a POSIX surface is never in `I_s` when acknowledged, because those surfaces apply synchronously (ADR-047 Rev-2 F-3); `I_s` may still hold other surfaces' writes at that moment |
| D5b | **Control-plane log** `L_cp` | The control plane's Raft log: the shard map `M`, tenants, namespaces, policies, placement, device and node lifecycle (ADR-049 §D2, ADR-050). It has its own base below its own compaction point, as D4. **System truth** `𝕋 = (⨆_s 𝕋_s , L_cp)`; (O) and (D) apply to `L_cp` as to every `L_s` |
| D6 | Shard map `M(t)` | Partitions each namespace's `hashed_key` space among the shards live at `t` (`I-L15`); split and merge change it. System state `σ(t) = ⨆_{s ∈ M(t)} σ_s(t)`, a disjoint union. This is a **definition**, so (T) has to say more than it |
| D7 | Chunk store `C` | `ChunkId ⇀ Envelope`, write-once (`I-C1`). `id = HMAC_{k_t}(plaintext)` by default, `H(plaintext)` for tenants that opt in to cross-tenant dedup (`I-K10`, §7 G37). `durable(C, t) ⊆ dom C` — chunks meeting the durability standard at `t` |
| D8 | References `refs(σ)` | The chunk IDs referenced by the compositions in `σ` |
| D9 | View | Descriptor `d` with projection `π_d : State → View_d`. A view at watermark `w` is `π_d(σ_s|≤w)`, where `σ_s|≤w = fold(σ⁰_s, L_s[..w])` is the fold of the truth up to sequence `w`. A **pin** keeps a prefix `w` readable until its TTL expires (`I-V4`). `Live(t)` — the prefixes readable at `t`: each shard's current state plus every unexpired pin |
| D10 | Principals `P` | Tenant workloads, tenant admins, the cluster admin, Kiseki processes, and the adversaries of `A-E4` (malicious insider, physical thief, network observer). `keys(P)` — the key material `P` holds, **or may cause to be used on its behalf**: a workload authorized for `t` has `K_t ∈ keys(P)` in this sense, because the gateway decrypts for it (`I-T1`, `I-T4`; §7 G36b) |
| D11 | Observation `obs_P(E)` | Everything `P` can observe in execution `E`: bytes on any device it can read, traffic on any link it can watch, logs, metrics, admin / advisory / telemetry responses, timing. A **random variable** over the system's coins (nonces, key generation). `obs_P^{≥τ}(E)` — the part observed at or after `τ`. `obs_P^{∖t}(E)` — the part outside `t`'s **client domain**: the processes of workloads authorized for `t` and the compute nodes they run on, including the client library's cache there (`I-CC2`, §7 G36b) |
| D12 | Tenant-equivalence `E ≈_t E'` | `E` and `E'` differ only in tenant `t`'s plaintexts, and agree on (a) the length of every plaintext — of every chunk, which under content-defined chunking is a function of content, not only of total length, and of every delta payload (names, attributes, inline data; `I-L7`), which `I-T1` declassifies except where `I-K14` padding applies (§7 G36a); (b) for tenants that opt in to cross-tenant dedup, the chunk ID `H(p)` of each chunk `p`, which lets anyone who sees chunk IDs confirm a candidate plaintext and subsumes equality with another tenant's; (c) for every other tenant (the default, §7 G37), which of `t`'s own chunks are equal — the per-tenant keyed ID still deduplicates within the tenant. (a)–(c) are the **declared declassification**: `A-K4` accepts (b); `I-X2` and `I-K10` imply (c); (a) follows from the chunking rule in `ubiquitous-language.md` and **no assumption yet accepts it** (G27). **Structure is common to `E` and `E'`** (§7 G38): only `t`'s plaintexts differ, so which objects each tenant owns and references, every cleartext delta header (`I-K3`), and so **which tenant references which chunk** are declassified, not hidden. Shards are single-tenant and a delta's header names its shard, so attribution is visible by construction |
| D13 | Audit log `𝒜` | Append-only sequence of audit records. `π_t(𝒜)` — tenant `t`'s export; `π_adm(𝒜)` — the cluster-admin view |
| D13b | Security-relevant events `E_sec` | The **closed** set of event classes clause (A) quantifies over — enumerated in §4 (A). An event outside it is not required to be audited. Adding a class is a spec change |
| D14 | `ack(δ, t)` | The client receives success, at time `t`, for the write carrying `δ` |
| D15 | Abstraction `α_X` | For a physical store `X`, the map from its contents to the object of this table it represents. The composition store's is `α_cs`, onto `κ_s,b` |

---

## 2. Axioms

Assumed, not proven. A clause may fail outside them; it must not fail
inside them.

**Ax-F — the failure model `F`.** An execution is in `F` iff:

| # | Axiom | Source |
|---|---|---|
| F1 | Nodes crash-stop or crash-recover; no Byzantine behaviour on consensus or replication paths | `F-I2`, `F-C1` |
| F2 | Per Raft group, fewer than a quorum of voters lose durable state between repairs. Quorum loss (`F-C2`) is outside `F`: availability may go, safety may not | `F-C2` |
| F3 | Per chunk, fewer fragments are lost between repairs than its durability strategy tolerates. `F-D5` is outside `F` | `F-I4`, `F-D5`, `I-C4` |
| F4 | No whole-cluster correlated power loss inside the flush window, unless `sync_per_write` is set. The window is **per tier**: each tier declares its loss window and no store of it may hold acked-but-unflushed data older than that (ADR-049 §D4.6) | `I-L5`, `I-CS1`, `I-DI11`, ADR-029 |
| F5 | Partitions are arbitrary; messages may be delayed, reordered, duplicated or lost | `F-I3` |
| F6 | Failures recur without bound; repair may complete between them | — |
| F7 | Tenant KMS availability is the tenant's responsibility; its permanent loss is outside (D) and inside (N) — see C3 | `A-K7b`, `F-K2` |

F6 is what turns "redundancy can be restored" into a requirement rather
than a nicety: a record that survives one failure but cannot be
re-replicated is lost to a sequence of failures every one of which `F`
permits (§7, G2).

**Ax-C — cryptography.** The AEAD (AES-256-GCM) is IND-CCA secure; `H`
is collision-resistant; HMAC is a PRF; keys are generated with full
entropy (`I-K7`, `A-R1`). Every link that carries tenant data is
authenticated and encrypted. `I-PN7`'s plaintext NFS fallback, which
needs two flags, takes a deployment outside the theorem (§7 G36d).

**Ax-K — key custody.** `K_t` is held only by tenant `t`'s KMS and by
processes inside `t`'s trust domain (`I-T3`, `I-O3`).

**Ax-H — time.** HLC is monotonic per node and merges by the Lamport
rule (`I-T5`). Wall clock is authoritative only for durations; any bound
expressed in wall time inherits the clock quality of the nodes measuring
it (`I-T6`).

**Ax-S — partial synchrony.** After some unknown time GST, every message
between two non-crashed, connected nodes is delivered within an unknown
bound Δ. Before GST, F5 holds unrestricted. Only (P) uses Ax-S; no
safety clause may depend on it. Without it (P) is unprovable: no
deterministic consensus terminates under unbounded delay (FLP).

---

## 3. The theorem

> **For every execution `E ∈ F`, Kiseki satisfies (T) ∧ (O) ∧ (D) ∧ (R)
> ∧ (I) ∧ (N) ∧ (A) at all times, and (P) after GST (Ax-S) whenever the
> quorums of F2 are reachable.**

The first seven clauses are **safety**: they may never be violated, even
while the system is unavailable. (P) is **progress**: it may lapse before GST
or while quorums are unreachable, and must return once both hold.

In one sentence: *the filesystem is the fold of a replicated, append-only
log over a durable base; every read is a projection of a durable prefix
of that fold; nothing acknowledged is lost, nothing visible dangles,
every security-relevant act is recorded, and to anyone without a
tenant's key the system is independent of that tenant's plaintext.*

---

## 4. Clauses

### (T) Truth — state is a function of the truth

```
∀t, s.   α_cs(composition store of s) = κ_s,b(t)          (refinement)
∀t, X.   X not in 𝕋  ⇒  α_X(X) = π_X(σ_s|≤w_X) for its watermark w_X ≥ b   (no second truth)
split or merge at t:   σ(t⁻) = σ(t⁺)                      (topology is invisible)
shard s retired at t  ⇒  I_s(t) = ∅                        (no intent outlives its shard)

compaction:  b ≤ b'  ⇒  fold(κ_b , L[b..]) = fold(κ_b' , L[b'..])   where κ_b' = fold(κ_b , L[b..b'])
```

`σ = ⨆ fold(κ, L[b..])` is D6's definition and asserts nothing. The
content of (T) is the first three lines: the physical base **is** `κ`;
nothing outside the truth is authoritative — every other store is a
projection of some prefix of it, at the store's own watermark, never
behind the boundary; and changing the shard map
changes no state — a split carries every name to exactly one child, and
a merge loses none. The compaction line holds by construction (`foldl`
over a concatenation is `foldl` over its parts); what makes advancing `b`
harmless is the refinement line, not the algebra. Every store outside
the truth may be rebuilt from it (C1).

Splits and merges create new shards and retire the old ones (ADR-034),
so (O) holds per shard identity. A retired shard's pending intents must
be incorporated, or carried, before it retires; otherwise they are
acknowledged writes in no log.

Intents are truth that is not yet state. Incorporation is the only
transition from `I_s` to `L_s`. It is deterministic — every intent is
appended in perspective order; last-writer-wins on a name is how
`apply` resolves them, not a reason to drop one — and idempotent in two
ways: an intent whose sequence the log already holds is a re-gather and
is dropped (ADR-047 Rev-2 F-2), and a client retry, which arrives with a
new sequence, is recognised by its client idempotency key (ADR-047 §4).

### (O) Order — one log per shard

```
t ≤ t'          ⇒  L_s(t) ⊑ L_s(t')                    (append-only)
replicas r, r'  ⇒  L_s^r ⊑ L_s^r'  ∨  L_s^r' ⊑ L_s^r   (no split-brain)
each acknowledged write appears in L_s at most once,
  and exactly once after its incorporation             (idempotent append)
incorporation order = perspective-sequence order       (ADR-047 §1)
```

Order across shards is causal only (HLC, `I-T7`), never total.

### (D) Durability — nothing acknowledged is lost

```
ack(δ, t)  ⇒  □ ( δ ∈ I_s  ∨  δ ∈ L_s )                     (L_s logical, D2)
ack(δ, t)  ⇒  □ ( refs(δ) ⊆ durable(C) )     while any composition references them
δ ∈ L_s ∪ I_s, tenant t  ⇒  decryptable by t's authorized principals, until destroy(K_t) or F7
```

and **the truth itself** — `κ_s,b`, `L_s[b..]` and `I_s` — is held to the
quorum standard, and after any failure `F` permits it can be **restored
to full redundancy**. The second half is not implied by the first; F6 is
why it is needed (§7, G2).

Membership in the logical log is the test, not the presence of `δ`'s
effect: a later write may overwrite or delete that effect, and that is
not loss. A pruned `δ` is held physically as `κ`, which is why the base
is part of the truth. The third line closes the case where every byte is
durable and the key is not: losing a system key epoch loses the data.
Destroying `K_t` is the one sanctioned exception — it is what (N)'s
shred line requires.
`I-K6` covers rotation; no lemma yet states that system key material is
itself durable (G16).

### (R) Reads — every answer is a projection of a durable prefix

A read either fails with a typed error, or returns `π_d(σ_s|≤w)` for
some `w ≥ floor`, where the surface sets the floor (`I-V3`):

```
POSIX / NFS / FUSE      floor covers every write the reader's own client had acknowledged before the read began
                        (I-V3), and every other client's write whose close or fsync completed before it
S3 / object / native    now − time(floor) ≤ max(view preference, compliance floor)    (I-K9, I-CS2)
                        and covers the client's perspective sequence if it presents one (ADR-014)
```

A read touching several shards returns, per shard `s`, a projection of
some `w_s ≥ floor_s`; no cross-shard cut is promised (C6). (R) does not
require monotonic reads — two reads may be served from prefixes in
either order — and no lemma currently adds that for any surface.

Forbidden outright: an answer that is not a projection of a prefix at or
above the floor. That covers a state that skipped a range (C4), and a
"not found" that no such prefix supports: a node that cannot serve a
prefix must answer unavailable, not absent. An object absent from the
prefix served may be reported absent — that is the bounded staleness
`I-CS2` permits and ADR-014 describes for S3. Unavailable is permitted.
Wrong is not.

### (I) Integrity — nothing visible dangles, nothing needed is reclaimed

```
∀ w ∈ Live(t):    refs(σ_s|≤w) ⊆ durable(C)
chunk c leaves C  ⇒  refcount(c) = 0  ∧  no retention hold on c  ∧  no w ∈ Live(t) references c
δ leaves the retained suffix  ⇒  every consumer, unexpired pins included, has passed δ  ∧  κ_s,b covers δ under (D)
```

The pin condition is not redundant. `refcount` counts the current state,
and an unexpired pin (`I-V4`) can hold an older prefix that references a
chunk the current state has dropped. `I-C2` alone does not discharge the
second line; `I-V4` — pins hold back GC until they expire — supplies
the rest. An expired pin is out of `Live` and protects nothing: that is
`I-V4`'s revocation.

A pin is a consumer for the third line too. `σ_s|≤w` for `w < b` cannot
be computed from `(κ_b, L[b..])`, so a pinned prefix behind the boundary
would be a store that is not a function of the truth — which (T)
forbids. The boundary therefore does not pass an unexpired pin; that is
what `I-V4` means by pins holding back GC until they expire.

### (N) Isolation — independence from plaintext without the key

```
∀t. ∀P with K_t ∉ keys(P):   E ≈_t E'  ⇒  obs_P^{∖t}(E) ≈_c obs_P^{∖t}(E')
after destroy(K_t) at τ:     ∀P, Kiseki included:  E ≈_t E'  ⇒  obs_P^{≥τ+β}(E) ≈_c obs_P^{≥τ+β}(E')
                             where β is the larger of the I-K15 bound and I-CC12's wipe bound
```

Equality would be false: different plaintexts encrypt to different
bytes, and the bytes are observable. The clause is computational because
Ax-C is. The shred line covers only what is observed after the bound — a
workload that read plaintext before `τ` keeps it, and no system can take
it back.

The client edge is exempt by design, and the formula says so in two
places. First, a workload authorized for `t` receives plaintext (`I-K2`,
`I-PN3`) because it acts with `t`'s authority, so `K_t ∈ keys(P)` for it
(D10). Second, line 1 observes only `obs_P^{∖t}`. Whoever reads the
compute node that runs `t`'s workload attacks `t`'s own client domain,
and that domain includes the client library's cache, which holds
plaintext (`I-CC2`). Line 2 still covers that cache, because `I-CC12`
wipes it within `β` (§7 G36b, G36c). `≈_t` carries the declared declassification of D12 — the
property is exactly as strong as that relation, and no stronger.

### (A) Accountability — every security-relevant act is recorded

```
e ∈ E_sec  ⇒  e is recoverable from 𝒜 ∪ 𝕋, in at least one of four ways:
               (a) a record of e in 𝒜
               (b) an aggregate record in 𝒜 preserving the fact of e and the count of its class
               (c) e is itself an entry of 𝕋 — a log entry or an intent — while that entry is retained
               (d) a gap record in 𝒜 naming the class, tenant and interval lost — only under
                   I-A5's safety valve, and never for a tenant in backpressure mode
𝒜 is append-only and satisfies (D)
π_t(𝒜) is complete for t
π_adm(𝒜) reveals nothing (N) forbids
```

(b) is ADR-057 R2 (`ReplicationBlocked` is sampled); (c) is ADR-057 R1
(`ShardSplit` is not copied into the audit log at the time, because the
log records it). Without them the clause would demand a second record of
facts the truth already holds, with its own drift risk.

Route (d) is the one place the specification deliberately trades a
safety clause for progress. `I-A5` (Confirmed) and ADR-009 let data GC
proceed when a tenant's audit export stalls past its threshold: "storage
exhaustion is worse than an auditable gap". The gap is recorded, so the
*fact* that events were lost is recoverable even though the events are
not. A tenant that opts into backpressure gets (A) without route (d),
paid for with throttled writes. (A) is therefore exactly as strong as
each tenant's audit mode, and no stronger.

Route (c) lasts only as long as the entry does. Logs are pruned (`I-L4`)
and shards retired (ADR-034), so **before an entry that is some `e`'s
only record leaves its log, `𝒜` must hold a record of `e`** — which is
exactly `I-A4` (the audit log is a GC consumer) — or, under the safety
valve, a route-(d) gap record. Route (c) defers the audit record; it does
not waive it.

**`E_sec`, enumerated.** Every class is pinned to the lemma that
requires it; the set is closed (D13b).

| Class | Required by | Recorded as |
|---|---|---|
| Tenant data-plane operations (S3, NFS, FUSE, native) | `I-NG7` | (a) |
| Lease acquire / release; renewals as aggregates | `I-NG23` | (a), (b) |
| Key lifecycle — rotation, destruction / crypto-shred, post-shred cache wipe, provider configuration and migration | `I-A7` (G34); ADR-057 §1 | (a) |
| Tuning-parameter changes | `I-A6` | (a) |
| Cluster-admin modifications to pools holding tenant data, to the affected tenant's shard | `I-T4c` | (a) |
| Device lifecycle transitions | `I-D2` | (a) |
| Node lifecycle transitions | `I-N6` | (a) |
| Advisory lifecycle, budget breaches, policy violations | `I-WA8` | (a), (b) |
| Policy changes, and policy-enforcement denials | `I-A7` (G34); ADR-057 §1 (`PolicyChange`, `ReplicationBlocked`) | (a), (b) |
| Cluster-admin access to tenant config, logs or data, and the tenant-admin approval that permits it | `I-A7` (G34) | (a) |
| Shard topology changes — split, merge, map updates | `I-A7` (G34); ADR-057 R1 | (c), then (a) before the entry is pruned or its shard retired |

This resolves the catalogue's long-deferred "audit event enumeration"
item. It is a **spec** enumeration; which of these the code emits is
ADR-057's and its escalation's concern, not this file's.

### (P) Progress — whenever F2's quorums are reachable

Every request completes in bounded time. A request that is well formed,
authorized, within quota and within capacity is **answered, not
rejected**: a write is acknowledged, and a read returns an answer that
(R) permits. A typed error is permitted only when one of those
conditions fails or the target's quorum is unreachable. Without that sentence a system that rejects everything
satisfies the theorem. Every quorum-durable intent is incorporated in
bounded time: the stability watermark advances on a majority, so one
slow replica cannot stall it (ADR-047 Rev-2 F-1). The GC boundary
advances whenever every consumer advances and the base meets `I-L4`'s
precondition (G2). No advisory, telemetry or cache component can
delay the data path.

---

## 5. Lemma index

Every invariant in `invariants.md` has exactly one role. The rule: an
ID's role is **the clause whose proof fails without it**. Corollaries
follow from the theorem and need no mechanism beyond the clauses' own
lemmas. Obligations (Π) are policy — thresholds, placement, quotas,
resource management, deployment shape — whose only correctness condition
is that they falsify no clause.

**The safety rows T, O, D, R, I, N and A are derived, not judged.** T to A
were derived in Phase 23b and N in Phase 23c, both on 2026-12-15.
- `verification/theorem/TheoremDerivation.lean` proves each of the six
  clauses from lemma hypotheses, one per ID.
- `TheoremNDerivation.lean` does the same for (N) and for (A)'s
  `π_adm` line. The build rejects a hypothesis
a proof does not use, and `verification/lemma-index.py` fails unless:

- each ID in a safety row is a hypothesis of that clause's proof;
- each hypothesis's row is one of the clauses whose proof takes it.

There are no exceptions left. The P, C and Π rows are still judgement:
(P) is stated, not proved (§8).

**ρ (refinement)** holds a safety invariant that no clause's proof uses
because it states a rule *below the abstract model*. The model has no
caches, no hydrator, no wire protocol, no devices and no chunk content. A
ρ entry `X→Y` says that X is how the implementation meets lemma Y for one
surface or mechanism. Y must be a lemma some clause's proof uses. X is
still a correctness requirement: violating it can falsify Y. It is not
policy, and a ρ invariant is not optional.

The counts below are derived from this table, not maintained separately.

<!-- lemma-index:begin -->
| Role | Invariants | Count |
|---|---|---|
| **T** | I-X3, I-V1, I-L14, I-L17 | 4 |
| **O** | I-L1, I-L3, I-L15, I-L16 | 4 |
| **D** | I-L2, I-L5, I-CS1, I-K6, I-N3 | 5 |
| **R** | I-V2, I-V3, I-V5, I-CS2, I-K9 | 5 |
| **I** | I-L4, I-C2, I-C2b, I-V4 | 4 |
| **N** | I-T1, I-T3, I-K1, I-K2, I-K4, I-K10, I-K15, I-L7, I-Auth1, I-WA5, I-CC12 | 11 |
| **A** | I-A1, I-A2, I-A3, I-A6, I-A7, I-T4c, I-D2, I-N6, I-NG7, I-NG23, I-WA8 | 11 |
| **P** | I-L6, I-K12, I-K18, I-O1, I-O9, I-N2, I-N7, I-WA2, I-SE6, I-SF7, I-PN5, I-PN9, I-CC9, I-NG8, I-NG11, I-NG14, I-NG28, I-FUSE-1, I-FUSE-2, I-FUSE-3, I-FUSE-4, I-FUSE-7, I-FUSE-8 | 23 |
| **C** | I-L8, I-NG4, I-K5, I-K11, I-CS3, I-WA1, I-WA9, I-PN2, I-CC8 | 9 |
| **ρ** | I-L9→I-L3, I-CP1→I-X3, I-CP2→I-X3, I-CP3→I-X3, I-CP6→I-X3, I-CP9→I-V2, I-SF5→I-N3, I-NG22→I-V2, I-O5→I-L14, I-T5→I-L1, I-T7→I-L1, I-NG5→I-L16, I-NG10→I-L1, I-NG12→I-L1, I-NG18→I-L16, I-NG24→I-L16, I-C1→I-L5, I-C8→I-L5, I-D1→I-L5, I-D4→I-L5, I-D5→I-L5, I-N4→I-N3, I-N5→I-N3, I-SF3→I-N3, I-SE1→I-C2, I-SE2→I-C2, I-SE4→I-C2, I-CP-Move→I-X3, I-CP4→I-V2, I-CP5→I-V2, I-CP5b→I-V2, I-NG2→I-V2, I-NG3→I-V5, I-NG6a→I-V2, I-NG6b→I-V2, I-NG16→I-V2, I-CC1→I-V2, I-CC3→I-CS2, I-CC5→I-CS2, I-CC6→I-CS2, I-CC7→I-V2, I-CC11→I-V2, I-CC13→I-V2, I-O8→I-CS1, I-SE3→I-C2, I-A4→I-L4, I-X1→I-T1, I-X2→I-K10, I-T4→I-T3, I-K3→I-L7, I-K8→I-K4, I-K13→I-Auth1, I-K17→I-K4, I-K19→I-T3, I-O2→I-L7, I-O3→I-T3, I-NG1→I-T1, I-NG15→I-T1, I-NG17→I-T1, I-NG20→I-WA5, I-NG21→I-Auth1, I-NG25→I-Auth1, I-WA3→I-WA5, I-WA4→I-WA5, I-WA6→I-WA5, I-WA10→I-WA5, I-WA11→I-WA5, I-WA14→I-T1, I-WA15→I-WA5, I-CC2→I-CC12, I-PN1→I-T1, I-PN3→I-Auth1, I-PN7→I-Auth1 | 73 |
| **Π** | I-L10, I-L11, I-L12, I-L13, I-C3, I-C5, I-D3, I-T2, I-O4, I-O6, I-O7, I-K20, I-Auth2, I-N1, I-WA7, I-WA12, I-WA13, I-WA16, I-WA17, I-WA18, I-WA19, I-SF1, I-SF2, I-SF4, I-SF8, I-CC10, I-PN4, I-PN6, I-PN8, I-NG9, I-NG13, I-NG19, I-NG27, I-FUSE-5, I-FUSE-6, I-TQ1, I-TQ2, I-TQ3, I-TQ4, I-SE5, I-DI1, I-DI2, I-DI3, I-DI4, I-DI5, I-DI6, I-DI7, I-DI8, I-DI9, I-DI10, I-DI12, I-DI13, I-C4, I-C6, I-C7, I-DI11, I-T6, I-SF6, I-A5, I-K7, I-K14, I-K16, I-Auth3, I-Auth4, I-NG6c, I-NG26 | 66 |
<!-- lemma-index:end -->

**44 safety lemmas, 23 progress
lemmas, 9 corollaries, 73 refinements, 66 obligations — 215.** The
derivation needs 32 lemmas for (T)(O)(D)(R)(I)(A). Before it, those six
rows held 82 IDs, and 4 of the lemmas it needs did not exist (G34).
(N) and the `π_adm` line need 12 lemmas: the 11 of row N, plus `I-A3`.
Before Phase 23c, row N held 45 IDs. The other 34 are refinements of a
lemma (N)'s proof uses (27) or obligations (7): `I-K7` is Ax-C's AEAD,
`I-K14` is an opt-in that D12 (a) prices, and the rest are deployment
choices and DoS tunables.
`I-L4`, where G1 and G2 surfaced, is still one of the four (I) lemmas.

---

## 6. Corollaries

| # | Corollary | From | States it |
|---|---|---|---|
| C1 | Every view, cache and materialization **other than the truth** is disposable: it can be dropped and rebuilt from `𝕋`. The composition store **below `b`** is not covered — it *is* `κ_b` (D4) | T, R | `I-V1`, `I-CC8`, `I-PN2` |
| C2 | **Crypto-shred**: destroying `K_t` makes every observation independent of `t`'s plaintext, within the `I-K15` bound. Holds for caches only because `I-CC12` wipes them inside that bound | N | `I-K5` |
| C3 | **Losing** a tenant KMS is indistinguishable from crypto-shred: (N) cannot tell destruction from loss | N, F7 | `I-K11` |
| C4 | **No consumer may advance past a gap.** A state that skipped `L[a..c]` is not `σ|≤w` for any `w`, so (R) forbids serving it. Applies to every consumer — hydrator, view stream processor, audit | R | `I-CP5` (hydrator only, today) |
| C5 | **Every gap is recoverable.** Under (D) for the base, a consumer behind `b` restarts from `κ_b`. A compaction-gap halt is therefore transient by construction; a halt that cannot clear is a (D) violation, not a state to operate in | D, T | — (§7, G2) |
| C6 | Cross-shard operations cannot be atomic: atomicity needs a total order across the shards involved, which (O) does not provide | O | `I-L8`, `I-NG4` |
| C7 | Hints cannot affect correctness: no safety clause mentions a hint, so a hint acts only through (P) | T–A | `I-WA1`, `I-WA9` |
| C8 | Federation: the theorem holds per site; across sites the truths converge eventually and nothing stronger | O, D | `I-CS3` |
| C9 | **Placement is invisible to the truth.** Tiering, slab compaction, device evacuation and rebalancing move bytes between locations but never change `σ`: where a chunk lives is recorded against the chunk, not in the folded state, so a migration emits no delta and needs no cross-shard step | T, I, C6 | `I-SE1` (as restated 2026-12-15) |

---

## 7. Gaps found when the theorem was first written, and their resolution

Stating the theorem exposed six places where the lemmas, as written,
could not prove it. Each is resolved **at the specification layer** on
2026-12-15. None of the resolutions is enforced yet; enforcement status
lives in `architecture/enforcement-map.md` and `escalations/`, not here.

### G1 — (T) was false as specified

`I-L4` permits deleting deltas below `b`. `I-X3` ("fully reconstructible
from its shard's deltas") and `I-V1` ("derivable from its source shard(s)
alone — no external state") were both Confirmed. Once anything is
pruned, `σ ≠ fold(σ₀, L_s)`, so the three rows could not all hold. The
design conversation's "the log, not any materialized state, is
authoritative" (`docs/analysis/design-conversation.md` §2.1) was the
same claim in prose.

**Resolution.** The truth is the pair `(κ_b, L[b..])` (D4, D5), and the
compaction lemma (T) is what makes advancing `b` harmless. `I-X3` and
`I-V1` are amended to reconstruct from the base plus the suffix. The
base is a defined term in `ubiquitous-language.md`.

### G2 — (D) did not cover the base, and redundancy could not be restored

With G1 fixed, (D) must hold for `κ_b`. As built, the base exists as N
node-local composition stores, each **independently derived** from the
log while the log still held the range — not replicated, not
transferable. A replacement node cannot obtain one; its hydrator halts.
So redundancy of the base decays monotonically and cannot be restored —
and F6 permits exactly the sequence of single failures that exhausts it.
(Mechanism and evidence: escalation
`2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md` §3a.)

**Resolution.** `I-L4` gains a precondition: the boundary may advance
only when `κ_b` is durable to the quorum standard **and obtainable by
any replica that joins the shard**. Until a construction provides that,
`b` does not advance.

This is not a new decision. ADR-040 (Accepted) §D6.1 states that
rebuilding from deltas is correct *"as long as the snapshot exposes the
full delta history"*, and §D6.2 names the construction for when it no
longer does — a snapshot carrying the materialized state, ratified by a
sibling ADR. Pruning shipped without §D6.2, which broke §D6.1's
precondition. The earlier ADR wins; the amendment to `I-L4` makes its
precondition a rule instead of a remark.

The escalation's asks resolve as follows at the spec layer. **Ask 1**
(which invariant gives): neither (T) nor (D); `I-L4` narrows, and the
construction is ADR-040 §D6.2. **Asks 2 and 3** (the latch; whether
503 covers a permanent halt): by C5 there is no unrecoverable
population once G2 holds — the latch becomes "re-bootstrap in
progress", and a bare "clear" that turns 503 into 404 is forbidden by
(R). **Asks 4 and 5** (the view stream processor): `I-L4` already
requires *all* consumers, views included, to hold the boundary, and C4
forbids advancing past a gap — both are enforcement gaps against an
unchanged spec. **Ask 6** is record-keeping and stands.

### G3 — (N) was overstated

`I-T1` said "fully isolated". Under the default global-hash dedup
(`I-K10`), whether two tenants hold the same plaintext is observable —
`A-K4` records this as validated and accepted, and `I-K10`'s "zero
co-occurrence leak" for opted-out tenants implies it. Lengths are
observable as well (`I-K14`'s padding addresses only the compressed
case).

**Resolution.** `I-T1` states the declassification, and D12 makes it
part of the definition of `≈_t`. Nothing about the system changes; the
claim now matches it.

### G4 — the failure model existed only as qualifications

`F` was spread across `I-L5`'s and `I-CS1`'s 2026-12-14 qualifications
and `failure-modes.md`. A durability claim without its failure model is
not a claim. **Resolution:** Ax-F (§2). `I-L5` and `I-CS1` now point to
it.

---

### G5 — the truth omitted ADR-047's intents (found the same day)

As first stated, (D) required every acknowledged delta to be in the log
or the base. Under ADR-047 — built, per `enforcement-parity.md` — an S3
or native write is acknowledged once its intent is quorum-durable and
reaches the log only at incorporation. In between it is in neither, so
the first statement was false for the shipped write path.

**Resolution.** The truth is a triple with the intent set `I_s` (D2b,
D5); (D) admits `I_s`; (O) makes incorporation order explicit; (P)
requires incorporation in bounded time. `I-L2`'s stale "current impl is
the stricter synchronous form" note is corrected in the catalogue.

### G6 — (A) quantified over an undefined set, and ignored two decisions

"Every security-relevant event is in 𝒜" had no definition of
security-relevant — the catalogue had carried "audit event enumeration"
as open since Layer 2 — and it contradicted ADR-057 (Accepted), whose R1
keeps shard splits out of the audit log and whose R2 samples
`ReplicationBlocked`.

**Resolution.** `E_sec` is a closed set (D13b) enumerated in §4 (A), each
class pinned to its lemma, and (A) requires recoverability from
`𝒜 ∪ 𝕋` in one of three stated ways.

### G7–G17 — defects in the statement itself (adversarial re-read, same day)

G1–G6 were lemmas that could not prove the theorem. These eleven were
the theorem stating something false, unprovable or empty. Each is fixed
in place above; the table records what was wrong.

| # | Clause | Defect | Fix |
|---|---|---|---|
| G7 | (N) | Required `obs_P(E) = obs_P(E')`. Different plaintexts encrypt to different bytes, so this is false the moment anything is stored. The shred line also covered observations made *before* destruction | `≈_c` over observations as random variables (D11), matching Ax-C. Shred line restricted to `obs^{≥τ+β}` |
| G8 | (D) | "δ's effect is in κ" — undefined, and false once a later write overwrites δ, which is not loss | Membership in the **logical** log (D2) |
| G9 | (R) | Forbade reporting an object absent "while it exists", which `I-CS2` (Confirmed) and ADR-014 permit for S3. Used an undefined floor `w_p`; silent on multi-shard and monotonic reads | Floor defined per surface. Forbidden: an answer — including "not found" — that no prefix at or above the floor supports. Multi-shard and monotonicity stated |
| G10 | (I) | Reclamation keyed on `refcount`, which counts the current state; an unexpired pin can still reference the chunk | `Live(t)` (D9); reclamation also requires that no live prefix references `c`. `I-C2` alone is insufficient; `I-V4` supplies the rest |
| G11 | (P) | Unprovable: bounded-time completion under F5's unbounded delays contradicts FLP | Ax-S, partial synchrony; (P) holds after GST |
| G12 | (T) | Its first line was D6's definition — true by construction, asserting nothing | Refinement via an abstraction function (D15): the composition store **is** `κ`; nothing else is authoritative |
| G13 | (P) | Satisfied by a system that rejects every request with a typed error | Valid requests must succeed |
| G14 | (T) | Truth was defined over a fixed shard set; nothing required split or merge to preserve state | `σ(t⁻) = σ(t⁺)` across topology changes. Escalation `2026-12-12-split-midpoint-carry-loss-…` is the violation this names |
| G15 | (D) | The built ADR-047 ancient cutoff drops re-gathered intents behind a log-index cutoff during leader recovery (`raft_shard_store.rs` §"PART 8 §6", counter `kiseki_log_dedup_ancient_refused_total`). F5 permits a partition of any length. If an acknowledged intent that was **never incorporated** can reach that path, the shipped code violates (D) inside `F` | None to the clause: (D) is the spec. **Not checked** whether such an intent can reach the cutoff — an enforcement question for ADR-047's gate-2 |
| G16 | (D) | Durable ciphertext whose key is lost satisfies "nothing acknowledged is lost" | Decryptability line in (D). `I-K6` covers rotation only; no lemma states that system key material is durable — a lemma is owed |
| G17 | (N) | D12 declassified only cross-tenant plaintext equality. `H(p)` as chunk ID lets anyone who sees IDs confirm any candidate plaintext — more than equality with another tenant's data | D12 (b) declassifies `H(p)`, which is exactly what `A-K4` already accepts |

Also corrected: (A) said "exactly one" of its three routes; leases use
two. It now says "at least one". The lemma index is unchanged, but G10
and G16 show that the role assignment is a classification rather than a
derivation: `I-V4` (filed under R) is also load-bearing for (I), and (D)
now needs a lemma that does not exist.

### G18–G26 — conflicts between the clauses (consistency pass, same day)

The theorem describes the target, so a gap between it and shipped code
is an enforcement finding, not an inconsistency. These nine are the
theorem disagreeing with itself, or with a Confirmed lemma.

| # | Conflict | Fix |
|---|---|---|
| G18 | (D)'s decryptability line held "unless F7" only, so crypto-shred — which (N) requires — violated (D) | (D) holds until `destroy(K_t)` or F7 |
| G19 | (A) route (c) let the delta log be an event's only record, but logs are pruned and shards retired, so the record vanished. The topology it names lives in the control plane, which the truth did not include at all | Control-plane log in the truth (D5b). Route (c) holds only while the entry is retained; before it leaves, `𝒜` records the event — `I-A4`. **ADR-057 R1 narrowed accordingly** |
| G20 | (I) let the boundary pass an unexpired pin, but a prefix behind `b` is not computable from the truth, so (T) was violated | Pins are consumers: `b` does not pass one |
| G21 | (P) required a read of an object present in *some* admissible prefix to "succeed", while (R) lets a read be served from a prefix where it is absent | (P) requires an answer (R) permits, not a particular one |
| G22 | D5 said `I_s` is empty at every POSIX acknowledgement — false when other surfaces' writes are pending on the same shard | A POSIX write is never in `I_s` when acknowledged |
| G23 | (O)'s "at most once" relied on sequence dedup, but a client retry carries a new sequence (ADR-047 §4) | Dedup by sequence (re-gather) and by client idempotency key (retry) |
| G24 | Nothing stopped a shard retiring with intents pending, which would leave acknowledged writes in no log | `retired ⇒ I_s = ∅` in (T) |
| G25 | `I_s` was "quorum-durable" with `min_acks` unconstrained. An intent on fewer than a majority can be lost to failures F2 permits, and the recovery gather need not overlap it | `min_acks ≥ ⌊RF_s/2⌋ + 1` (D2b). **Not checked** whether shipped configurations meet it: under RF=N with a small `min_acks` they would not |
| G26 | "Last-writer-wins on a name" at incorporation read as dropping the losing intent — an acknowledged write in no log | Every intent is appended; LWW is `apply`'s resolution |

### G27–G30 — the theorem claimed more than the specification gives (correctness pass, same day)

Checked clause by clause against the Confirmed invariants and accepted
ADRs: does each clause say what the specification requires — no more, no
less? Four said more. In each case the specification is ground truth and
the theorem is corrected to it; where that exposes a risk nobody has
accepted, the gap is named.

| # | Clause | Overclaim | Fix |
|---|---|---|---|
| G27 | (N) | D12 declassified plaintext lengths only. `ubiquitous-language.md` specifies content-defined (Rabin) chunking, under which chunk lengths are a function of content, observable to anyone who sees chunk sizes | D12 (a) declassifies the chunking. **No assumption accepts this leak** — `A-K4` covers chunk IDs only. Owed: an assumption accepting it, or a padding rule. The shipped code chunks at a fixed 64 MiB, so today only total length leaks |
| G28 | (N) | D12 declassified nothing for opted-out tenants, but their keyed chunk IDs still deduplicate within the tenant, so equality among a tenant's own chunks is observable | D12 (c), implied by `I-X2` and `I-K10` |
| G29 | (R) | The POSIX floor covered only writes whose close or fsync had completed. `I-V3` (Confirmed) requires read-your-writes: a client sees its own acknowledged writes before close | The floor includes the reader's own acknowledged writes |
| G30 | (A) | Required every `E_sec` event to be recoverable. `I-A5` (Confirmed) and ADR-009 let GC proceed with a recorded gap when a tenant's audit export stalls | Route (d), a gap record, under the safety valve only; backpressure tenants keep (A) in full |

`hashed_key` was checked for the same kind of leak and is clean: it
derives from `(namespace_id, composition_id)` (`composition_hash_key`),
not from the object name, so routing does not allow name confirmation.

### G31–G33 — found by mechanizing the statement (Phase 23a, same day)

Writing each §4 line as a Lean definition over the abstract model
(`verification/theorem/`) forced three lines to say exactly what they
meant. Each was wrong as written.

| # | Clause | Defect | Fix |
|---|---|---|---|
| G31 | (T) | "α_X(X) is a function of 𝕋(t)" is false for every view that lags: while it catches up its content changes and the truth does not | Every store outside the truth is the projection of a prefix of it, at the store's own watermark, never behind `b` |
| G32 | D4 | `κ_s,b = fold(σ₀, L_s[..b])` is false for a shard created by a split or merge: its history before creation is in its parent's log, not its own | `σ⁰_s`, the state the shard was created with; D9's `σ_s|≤w` folds from it too |
| G33 | (A) | Said "three ways" and listed four. Route (c) named only log entries, but D5 makes the intent set part of the truth, and an acknowledged S3 or native write is an intent before it is a log entry | "Four ways"; route (c) covers log entries and intents |

The (A) block's last line was also split in two — `π_t` completeness and
`π_adm` disclosure — because they belong to different clauses: the first
is (A)'s, the second is (N)'s and is mechanized with it.

### G34 — found by deriving the clauses from the lemmas (Phase 23b, same day)

Proving each clause from lemma hypotheses found four clause lines that no
invariant supplied. They are now invariants:

| # | Clause line | Missing | Now |
|---|---|---|---|
| G34a | (T) topology is invisible | I-L14 covers merge; nothing covered split | `I-L17`: split preserves state |
| G34b | (O) idempotent append, (O) incorporation order, (T) no intent outlives its shard | `I-NG5` deduplicates native writes only, and only within 5 minutes; the order and retirement rules lived only in D2b and ADR-047 | `I-L16` |
| G34c | (R) object floor covers a presented perspective sequence | the line cited ADR-014 and no invariant | `I-V5` |
| G34d | (A) for key lifecycle, policy, admin access and topology events | the E_sec table pinned them to `I-K5`, `I-K20`, `I-T4` and ADR-057; of those only `I-K20` requires an audit record, and only for migration | `I-A7` |

The derivation also moved three IDs:

- `I-L3` from (T) to (O): append-only order is what it supplies.
- `I-L14` from (O) to (T): topology invisibility.
- `I-V4` from (R) to (I) and (D): a pinned prefix's chunks survive.

The table also changed in bulk:

- 46 safety IDs became ρ.
- 7 became Π: `I-C4`, `I-C6`, `I-C7`, `I-DI11`, `I-T6`, `I-SF6` and
  `I-A5`. `I-A5` is a *permission* (the safety valve), and a permission
  is never a lemma.

### G35 — found by bridging the protocol modules (Phase 23b, same day)

These came from mapping each protocol module into the abstract model
(§8). A bridge that has to contradict the spec to go through shows the
spec, the lemma index or the module is wrong, and the finding names
which one.

| # | Where | Defect | Fix |
|---|---|---|---|
| G35a | §5 ρ, `I-NG3` | It refined `I-CS1`. But `I-CS1` puts native on the asynchronous object surface (ADR-047 §F-3), so its POSIX visibility line does not apply to native reads at all. Mapping native reads to POSIX made the module falsify `I-CS1` for a second client, which `I-NG3` explicitly permits | `I-NG3→I-V5`: the same-client fsync floor is a presented-perspective floor, with the fsync lsn as the presented sequence |
| G35b | §5 ρ, `I-SE1`, `I-SE2`, `I-SE4` | They refined `I-L5`. Under ADR-048 rev 2 and C9 a compactor step never creates a reference, so `I-L5`'s step conjunct holds for any compactor. What the slab rules prevent is a *referenced* chunk losing durability | `→I-C2` |
| G35c | `I-CP6` | It copied ADR-040: after the retry budget, a *transient* skip is promoted to permanent and the hydrator advances. A transient delta is not structurally un-applyable, so D1 does not make it the identity. Advancing leaves the store differing from `κ_b` when the dependency arrives, which breaks (T)'s refinement line, and once pruned the acknowledged write is lost (`I-CS1`) | `I-CP6` amended: alarm and keep retrying, never advance. ADR-040 is the wrong layer: `specs/escalations/2026-12-15-hydrator-exhausted-retries-advances-past-an-acked-write.md` |

Bridging also found Lean defects. They are recorded in
`enforcement-parity.md` Phase 23b, and none is a spec change:

- `I_NG23` required route (a) for renewals, although `I-NG23` and the
  E_sec table allow (b).
- `NativeGatewaySemantics` still proved that proto-boundary rejections
  are not audited, against the current `I-NG7`.
- Several modules claimed IDs their theorems do not support.

### G36 — found by stating (N) in Lean (Phase 23c, same day)

| # | Where | Defect | Fix |
|---|---|---|---|
| G36a | D12 (a) | It declassified chunk lengths only, while `I-T1` (Confirmed) declassifies every plaintext length except where `I-K14` padding applies. A delta payload (names, attributes, inline data) is stored and sent as a ciphertext whose length is visible, so two executions whose payload lengths differ were `≈_t` and still distinguishable. (N) was false | (a) covers the length of every plaintext: chunks and delta payloads |
| G36b | D10, D11, (N) line 1 | The client-edge exemption was prose only. An authorized workload holds no `K_t` yet receives plaintext. A physical thief of the compute node that runs it reads the client cache, which holds plaintext (`I-CC2`). Both made line 1 false | D10: `keys(P)` includes key material `P` may cause to be used on its behalf. D11: `obs_P^{∖t}` excludes `t`'s client domain. Line 1 observes `obs_P^{∖t}` |
| G36c | (N) line 2, `β` | `β` was the `I-K15` bound, whose minimum is 5 s. `I-CC12` wipes cached plaintext within `min(key_health_interval, max_disconnect_seconds)`, which is 30 s by default. With a 5 s TTL the shred line was false for the client cache | `β` is the larger of the two bounds |
| G36d | Ax-C | `I-PN7` keeps a plaintext NFS fallback (two flags). Under it, tenant plaintext crosses a link in the clear and line 1 is false for a network observer | Ax-C: every link that carries tenant data is authenticated and encrypted. The fallback takes a deployment outside the theorem |

### G37 — the default dedup policy, and the tenant KEK (2026-12-15)

Found by resolving `escalations/2026-12-15-tenant-kek-wraps-no-secret.md`.
Neither part changes a clause; both change what the lemmas and D12 say.

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G37a | `I-K10`, `I-X2`, `I-T1`, D7, D12 (b)–(c), `A-K3`, `A-K4` | The spec made global-hash dedup the default. ADR-044 required per-tenant dedup for all tenant data, because a visible `H(p)` is a confirmation oracle for any guessed plaintext. The two contradicted each other, and the choice is a policy trade-off between confidentiality and storage | Owner decision: per-tenant (HMAC) dedup is the default, and cross-tenant dedup is an opt-in. D12 (b) now applies to opted-in tenants only. The default tenant's declassification is (c), which is smaller |
| G37b | `I-K3`, `I-K17`, `I-K20` | `I-K3` named a mechanism ("DEK wrapped with tenant KEK") that ADR-003 never built. `I-K17` and `I-K20` assumed the only wrapped thing is a chunk envelope | `I-K3` states the property: the DEK cannot be derived without the tenant KEK. `I-K17` binds the wrapped object's ID. `I-K20` re-wraps every tenant-wrapped secret, including the tenant root |

### G38 — tenant-to-chunk attribution (2026-12-15)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G38 | D12, ADR-017 | ADR-017 said the cluster admin cannot see which tenants reference which chunks. No invariant required that, and the soll rules it out. Shards are single-tenant, and a delta's cleartext header names its shard (`I-K3`), so every chunk reference is attributable. D12 kept the execution's structure fixed without saying so | Owner decision: attribution is declassified explicitly. D12 states that structure is common to `E` and `E'`. ADR-017 now promises only what the soll does: content stays hidden, while refcount and attribution are visible. The clause and the Lean statement are unchanged, because `EquivT` already varies contents only |

## 8. Mechanization

**The theorem is mechanized (Phase 23, completed 2026-12-15) in three
parts:**

- **Proven:** the safety half, from the lemmas.
- **Assumed:** a short list, given below.
- **Stated only:** progress.

`verification/theorem/TheoremMain.lean` holds the one statement:

```
kiseki_safety : ∀ S, AxCsym S → SafetyLemmas S.E → NLemmas S →
                T ∧ O ∧ D ∧ R ∧ I ∧ N ∧ A ∧ A_adm
```

`reference_satisfies_all` shows that some execution in F meets every
hypothesis and every clause.

### Proven

| Part | Where |
|---|---|
| Abstract model (D1–D15), failure model F, and every §4 line, one tagged `def` each. `theorem-sync --final` passes: 23 of 23 lines are stated and none is deferred | `TheoremModel.lean`, `TheoremFailure.lean`, `TheoremClauses.lean`, `TheoremCrypto.lean` |
| **(T)(O)(D)(R)(I)(A) derived from 32 lemmas** (`safety_from_lemmas`), for every execution, not only the reference's | `TheoremLemmas.lean`, `TheoremDerivation.lean` |
| **(N), both lines, and (A)'s `π_adm` line derived from 12 lemmas** (`clause_N`, `clause_A_adm`, `n_from_lemmas`), symbolically | `TheoremNLemmas.lean`, `TheoremNDerivation.lean` |
| **The theorem as one statement** (`kiseki_safety`) | `TheoremMain.lean` |
| Satisfiable: every execution of a reference system in F satisfies (T)–(A) (`reference_satisfies`). The reference meets all 32 + 12 lemmas (`reference_lemmas`, `ref_NLemmas`). `refS` meets every hypothesis of `kiseki_safety` (`reference_satisfies_all`) | `TheoremSatisfiable.lean`, `TheoremRefLemmas.lean`, `TheoremNReference.lean`, `TheoremMain.lean` |
| Not vacuous (`witness`, `n_witness`). The witness execution acks a write, answers a read with it, prunes past a stalled audit consumer and records the gap, pins, splits a shard and destroys a tenant key. In its security layer, an outsider without `K_0` sees tenant 0's sealed payload. Two contents differing in that payload are `≈_0` and give the outsider symbolically equal observations, while tenant 0's own workload tells them apart | `TheoremWitness.lean`, `TheoremNReference.lean` |
| **Key derivation** (§7 G37, ADR-003 Rev 2). Knowledge is closed under derivation as well as unwrapping, and `I_K4` requires that deriving a key of `t`'s domain needs a key of `t`'s domain. The reference derives each DEK from the system master key and the object's `K_t`-wrapped secret; its cluster admin holds the master key and still learns nothing (`n_witness`). Under Rev 1's derivation, a DEK from the master key alone, the same execution meets every other (N) lemma and (N) fails (`rev1_breaks_N`, `rev1_other_lemmas`) | `TheoremCrypto.lean`, `TheoremNReference.lean` |
| Each lemma's docstring is its `invariants.md` row, generated (`gen_lemmas.py --check`). §5's roles are checked against the proofs (`lemma-index.py`) | `gen_lemmas.py`, `verification/lemma-index.py` |
| Protocol modules support the lemmas: **all 10 surviving modules are bridged** (40 bridge theorems), most conditionally on stated hypotheses. 4 modules were retired. A bridge maps a module's model into this one and proves an abstract lemma, or a named conjunct of one, *from the module's own theorems* | `verification/theorem/Bridge*.lean`; verdicts in `enforcement-parity.md` Phase 23b and 23c |

Every proved theorem passes the independent `nanoda_bin` replay in
`verify.sh` and uses only `propext` and `Quot.sound`. That is 11 theorems for the theorem and 40 for the bridges, the `Kiseki.Theorem.*` entries of `REPLAY_DECLS`.

### Assumed

None of these is a Lean axiom. Each is a hypothesis of a theorem, or a
modelling choice stated here.

- **The lemmas.** `kiseki_safety` assumes them. Whether the code meets
  them is enforcement, and enforcement is outside this proof.
  `specs/architecture/enforcement-map.md` and the Anneal units carry that
  question.
- **The failure model F.** It enters where the lemmas are discharged:
  `reference_lemmas` takes `InF`. `kiseki_safety` does not take it,
  because the derivation never uses it.
- **Symbolic Ax-C** (`AxCsym`). `H` and each `Hm t` are injective, which
  is collision resistance and the PRF property read symbolically. A seal
  under an unknown key shows only its key name, nonce and length.
- **Computational soundness of the symbolic reading.** (N) is
  computational (`≈_c`). The proof is symbolic: equality up to renaming of
  keyed-MAC values (`SymEq`). That a symbolic proof transfers to IND-CCA
  AEAD and a PRF is a standard result for this class of protocol, but it
  is not proved here. It also needs the next assumption.
- **Nonce uniqueness.** Every seal uses a fresh nonce under its key
  (`I-K7`). The model shows nonces, and does not check that they are
  unique.
- **No timing channel.** D11 includes timing, but the model has no time
  beyond step order, so it does not cover timing, cache side channels or
  response-time covert channels (`I-WA15`). (N) as proven covers what is
  observed, not when.
- **Plaintext links are out of scope** (G36d). Under `I-PN7`'s two-flag
  plaintext NFS fallback, a deployment is outside the theorem.

### Stated, not proved

| Part | Where |
|---|---|
| (P) typechecks as `P`, with one definition per sentence of §4 (P). Each definition quotes its sentence. No theorem concludes `P`, and no proof uses it | `TheoremProgress.lean` |
| The 23 progress lemmas of §5 are not stated as hypotheses | — |

What the derivation does and does not say:

- A lemma is its row's reading **in the abstract model**. Where a clause
  line is temporal, the lemma is the per-step fact and the proof does the
  induction, as for (O) append-only, (D) ack, (D) and (I) chunk
  durability, the (R) object floor and (A). Where the line is a state
  predicate, the lemma states it and the derivation is close to
  restatement, as for (T) refinement, (D) decryptability and (I) prune.
  The latter still fix which ID carries which line. They do not show that
  the line follows from something weaker.
- The reference system records each event at the step that produces it,
  so (A)'s routes (b), (c) and (d) are never exercised.
  - The derivation does carry route (b), because `I_NG23` lets lease
    renewals be aggregated.
  - Routes (c) and (d) appear in no lemma.
- ρ invariants are not proven to refine the lemma they name, with one
  exception: where a bridge supports one, it does so through a module, a
  map and stated hypotheses, and the bridge says which.

What (N)'s derivation does and does not say:

- Each (N) lemma is a **placement rule**: where plaintext may lie, what
  wraps which key, and which ID a chunk carries. The proof is the
  argument that placement plus symbolic Ax-C gives indistinguishability.
  It does not show that any surface places data that way. That is
  enforcement, and the ρ entries name the surface rules that are meant
  to.
- `≈_t` is exactly D12, so (N) is as strong as D12's declassification
  and no stronger. A tenant opted in to cross-tenant dedup has its chunk
  contents pinned by their IDs. The proof therefore claims nothing about them, which is
  D12 (b)'s "confirm a candidate plaintext".
- In the reference model every principal observes every artifact, the
  strongest observer the model has.

What satisfiability does and does not say:

- It says the six clauses are **jointly consistent**: one system meets
  all of them at once, on every execution in F, and the witness shows
  that set of executions is not trivial. Reading had already found lines
  that contradicted each other (§7); until this proof nothing showed the
  repaired set could be met.
- The reference system is **idealized**. Each shard has one logical log,
  and every replica holds exactly that log, so (O)'s no-split-brain line
  holds by construction. Reads answer at the full log, or `unavailable`
  while intents are pending. It shows the clauses can be met. It does not
  show that a replicated system with real quorums meets them, and it says
  nothing about the code.
- F is modelled through its observable effect at this abstraction. F2
  bounds crashes by the copy count, F3 forbids chunk loss, and F7's
  `kmsLoss` is unrestricted. F1, F4, F5 and F6 impose nothing further
  here; `TheoremFailure.lean` says why for each.
- Writing the lines down found G31–G33, and stating (N) found G36 (§7).

What exists outside `verification/theorem/` is weaker in specific ways:

- The 24 Anneal units (`verification/inplace_*`) prove per-function
  contracts against production MIR. Each supports some lemma; none
  states a clause.
- The protocol modules (`verification/protocols/`) prove statements over
  their own small models, and none is connected to the code.
  - Phases 23b and 23c connected all ten surviving modules to this
    theorem by bridges, and each bridge supports a named abstract lemma.
    The `KeyEnvelopeSeparation` bridge assumes `I-K3` (`KeyOfOwner`).
    Its review found that ADR-003's tenant KEK wraps no secret, so the
    (N) lemmas fail for that design
    (`specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`).
  - Where a module claimed an ID that its theorems do not support, the
    claim was dropped. A bridge proof that contradicted the spec produced
    a finding (G35) instead.
  - Four modules were retired: `BlockJournalCrash`,
    `TierQuotaAccounting`, `DeviceInventoryBudgets` and
    `AuditOrderingAndAvailability`. No honest map existed, or the module
    had no non-vacuous decision to guard a step with.
  - `HydratorCompactionGap`'s immutable `fullLog` turned out to be the
    ghost log of D2, so it bridges to `I_X3`. It still has no boundary
    `b`, so it cannot support `I-V1`.
- G7, G10 and G11 are the kind of error a mechanized statement catches
  at once: a false equality, an unsatisfiable conjunction between two
  lines, and a progress claim with no synchrony hypothesis.
- "156 of 215 invariants claimed by a gated row" (180 named by some
  `.lean` file) counts lemmas that are mentioned, not clauses that are
  proven. Before the bridge review it was 202 of 211 named, and part of
  that came from claims the modules did not support.

The target was one statement: clauses (T)–(A) and (P) over the abstract
model with Ax-F explicit, plus a proof that the §5 lemmas imply them.
`kiseki_safety` meets it for the safety clauses. (P) is stated and not
proved, so (P)'s proof is what remains, together with computational
soundness for (N) and enforcement. That is also the test for whether a lemma earns its place: a lemma
the proof does not use belongs in ρ, in Π, or nowhere (§5). *(Amended
2026-12-15, Phase 23b. The sentence read "Π or nowhere"; the owner added
ρ, because an invariant that states how one surface meets a lemma is a
requirement, not policy.)*
