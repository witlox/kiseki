# Theorem — Kiseki

**Status**: Stated. The safety clauses are mechanized and proven from
the lemmas; (P) is stated, not proved (§8). Gaps found and resolved are
recorded in `theorem-gaps.md` (§7).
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
wrong, whatever its status column says.

Structure: Definitions (§1) → Axioms (§2) → Theorem (§3) → Clauses (§4)
→ Lemma index (§5) → Corollaries (§6) → Gaps (§7, a pointer) →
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
| D1 | Delta `δ ∈ Δ` | `(header, payload)`: header system-visible, payload tenant-encrypted (`I-L7`). `apply : State × Δ → State` is **total** — a structurally un-applyable delta applies as the identity (`I-CP6`), and so does a write of a file on a name that a directory has by then (`I-Acc7`) |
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
| D12 | Tenant-equivalence `E ≈_t E'` | `E` and `E'` differ only in tenant `t`'s plaintexts, and agree on (a) the length of every plaintext — of every chunk, which under content-defined chunking is a function of content, not only of total length, and of every delta payload (names, attributes, inline data; `I-L7`), which `I-T1` declassifies; for a tenant that has its data compressed (`I-K14`) a chunk is the compressed piece, filled up to a multiple of 4096 bytes, so its length too is a function of content, and the length of the piece is shown as well (§7 G36a, G61); (b) for tenants that opt in to cross-tenant dedup, the chunk ID `H(p)` of each chunk `p`, which lets anyone who sees chunk IDs confirm a candidate plaintext and subsumes equality with another tenant's; (c) for every other tenant (the default, §7 G37), which of `t`'s own chunks are equal — the per-tenant keyed ID still deduplicates within the tenant; (d) which of `t`'s object names are equal that are bound in one namespace, or were and are still in its log (§7 G45): a store looks a name up by a keyed token, `HMAC(namespace ‖ name, K)` under a key of `t`, so whoever reads the store sees a name used again, never the name; the token is also the routing key in the header of a delta about the name (ADR-033 §6), which shows the same. (a)–(d) are the **declared declassification**: `A-K4` accepts (b); `I-X2` and `I-K10` imply (c); (d) follows from D26e's lookup by keyed hash; (a) follows from the chunking rule in `ubiquitous-language.md` and **no assumption yet accepts it** (G27). **Structure is common to `E` and `E'`** (§7 G38): only `t`'s plaintexts differ, so which objects each tenant owns and references, every cleartext delta header (`I-K3`), and so **which tenant references which chunk** are declassified, not hidden. Shards are single-tenant and a delta's header names its shard, so attribution is visible by construction |
| D13 | Audit log `𝒜` | Append-only sequence of audit records, from a horizon on (D13c). Physically the audit group's log and the segments of records that it names. `π_t(𝒜)` — tenant `t`'s export; `π_adm(𝒜)` — the cluster-admin view |
| D13c | Horizon `h(t, c, x)` | One for each tenant, event class and node `x` that wrote the records: records of events before it have been removed from `𝒜` (`I-A8`). It starts at 0 and only advances. For each node, because the limits are a node's: that one is full says nothing of what another keeps |
| D13b | Security-relevant events `E_sec` | The **closed** set of event classes clause (A) quantifies over — enumerated in §4 (A). An event outside it is not required to be audited. Adding a class is a spec change |
| D14 | `ack(δ, t)` | The client receives success, at time `t`, for the write carrying `δ` |
| D15 | Abstraction `α_X` | For a physical store `X`, the map from its contents to the object of this table it represents. The composition store's is `α_cs`, onto `κ_s,b` |
| D16 | Identity, `who(q)` | An identity is what a tenant's own identity provider states of a person, a job or a service: issuer, subject and groups, or that the groups are unknown, as with a Kerberos ticket; and whether it is the tenant's admin, for which the tenant-admin certificate vouches (`I-T4`, D41). It is a value, not an object of Kiseki, which keeps no list of them. `who(q)` is the identity that the credential of request `q` carries, or `⊥` if it carries none. What a client merely says of itself, such as an `AUTH_SYS` uid, is a claim, and `who(q) = ⊥` |
| D17 | Rights list; `N_n(t)`; `need(q)` | Each object and directory has an ordered list of entries. An entry names whom it is for (an identity, a group, every identity of the tenant, or anyone, with an identity or without), allows or denies, names rights, and says whether it is for the thing itself, for what is made below it, or for both. The list is state: it belongs to the version of the object that `σ` holds. `N_n(t) = (l, Π)` is what the control plane holds of namespace `n` at `t`: the namespace's own list, which stands above all its directories, and its policy, or `none`. `need(q)` is what `q`'s operation needs, as pairs of a right and what it is on: to make an object, the right to add in its directory; to write one, to write it; to remove one, to delete it; to change a list, to change rights, and also to give a name to an object that never had one, on which nobody has a right but by office (`I-Acc10`) |
| D18 | `may(i, k, R, σ, N)` | For each pair in `R`, the first entry of the target's list that is for the target itself and for `i` and names the right allows it; the namespace and each directory above the target let `i` through, by the same rule, and for the right to add the target does so as well, since the new name is below it (what is above is told by the name, and a part of the name that is not a directory in `σ` lets everybody through); and `N`'s policy is `none` or allows `i` the right on `k`, the key that the request is about, which need not exist yet; to list a directory that is the directory, by its name; whether a directory lets `i` through, a policy is not asked. No entry means no, and what does not exist has no entries. The one exception: the tenant's admin has the right to change rights by office, whatever lists and policy say, and no other right (`I-Acc10`). For `⊥` those entries count that are for anyone, and all that deny. For an identity whose groups are unknown those that allow something to a group do not count, and those that deny it do. `σ|≤W` is the state in which each shard `s` stands at position `W(s)`: a directory and what is in it can be in different shards. `δ_Z` is how old `N` may be when it is applied (`I-Acc9`) |

---

## 2. Axioms

Assumed, not proven. A clause may fail outside them; it must not fail
inside them.

**Ax-F — the failure model `F`.** An execution is in `F` iff:

| # | Axiom | Source |
|---|---|---|
| F1 | Nodes crash-stop or crash-recover; no Byzantine behaviour on consensus or replication paths | `F-I2`, `F-C1` |
| F2 | Per Raft group, a majority of the voters keeps its durable state between repairs: of the voters that the group has at that time. Of four voters one may lose it, not two. While a change of voters is under way that holds for the old voters and for the new ones, each counted by itself (§7 G78). Quorum loss (`F-C2`) is outside `F`: availability may go, safety may not | `F-C2` |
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
authenticated, and either encrypts its channel or carries tenant data
only sealed — the RDMA bindings and the sealed link take the second route
(`I-NG29`). A sealed link need not prove to the client which server it is,
if each piece that comes over it is authenticated by what the client got
over an encrypted link (§7 G71).
`I-PN7`'s plaintext NFS fallback, which
needs two flags, takes a deployment outside the theorem (§7 G36d).

**Ax-K — key custody.** `K_t` is held only by tenant `t`'s KMS and by
processes inside `t`'s trust domain (`I-T3`, `I-O3`).
Where `t` has a key of its own (ADR-028, §7 G69), `K_t` is derived from two
halves: one in the tenant key group and one that `t`'s provider has wrapped.
Who has one of them does not hold `K_t`, and to destroy either destroys it.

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
> ∧ (I) ∧ (N) ∧ (A) ∧ (Z) at all times, and (P) after GST (Ax-S) whenever the
> quorums of F2 are reachable.**

The first eight clauses are **safety**: they may never be violated, even
while the system is unavailable. (P) is **progress**: it may lapse before GST
or while quorums are unreachable, and must return once both hold.

In one sentence: *the filesystem is the fold of a replicated, append-only
log over a durable base; every read is a projection of a durable prefix
of that fold; nothing acknowledged is lost, nothing visible dangles,
every security-relevant act is recorded, to anyone without a
tenant's key the system is independent of that tenant's plaintext, and inside a
tenant nobody is told or changes what their rights do not permit.*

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
`apply` resolves them, not a reason to drop one — and idempotent: a
write's identity is its perspective sequence, and what comes with a
sequence that the log already holds is dropped (ADR-047 Rev-3). That goes
for a re-gathered intent and for a write that the server itself sends
again. One request is one write. A client that repeats a request makes
another one, unless its idempotency key leads the server to the first
before the repetition gets a sequence; that is `I-NG5`, not this clause
(§7 G49).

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

and **the truth itself** — `κ_s,b`, `L_s[b..]` and `I_s` — and the
system key material it needs (`I-K21`) are held to the quorum standard, and after any failure `F` permits it can be **restored
to full redundancy**. The second half is not implied by the first; F6 is
why it is needed (§7, G2).

Membership in the logical log is the test, not the presence of `δ`'s
effect: a later write may overwrite or delete that effect, and that is
not loss. A pruned `δ` is held physically as `κ`, which is why the base
is part of the truth. The third line closes the case where every byte is
durable and the key is not: losing a system key epoch loses the data.
Destroying `K_t` is the one sanctioned exception — it is what (N)'s
shred line requires.
`I-K6` keeps every needed epoch in use through a rotation; `I-K21` holds
those epochs to the quorum standard of the truth (G16).

### (R) Reads — every answer is a projection of a durable prefix

A read either fails with a typed error, or returns `π_d(σ_s|≤w)` for
some `w ≥ floor`, where the surface sets the floor (`I-V3`):

```
POSIX / NFS / FUSE      floor covers every write the reader's own client had acknowledged before the read began
                        (I-V3), and every other client's write whose close or fsync completed before it
S3 / object / native    now − time(floor) ≤ min(view preference, compliance floor)    (I-K9, I-CS2)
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
plaintext in memory and, sealed under a key in memory, on its disk (`I-CC2`, §7 G68). Line 2 still covers that cache, because `I-CC12`
wipes it within `β` (§7 G36b, G36c). `≈_t` carries the declared declassification of D12 — the
property is exactly as strong as that relation, and no stronger.

The shred line's principals observe Kiseki's live nodes, including a node
that rejoins after `τ`. They do not read physical media below the
storage layer or backups taken before `τ`; those are outside the theorem
(§7 G41a, §8 *Assumed*).

### (A) Accountability — every security-relevant act is recorded

```
e ∈ E_sec, other than a data operation of a tenant in backpressure mode, and not before the horizon of its tenant, class and node  ⇒  e is recoverable from 𝒜 ∪ 𝕋, in at least one of four ways:
               (a) a record of e in 𝒜 — for a deferred class, owed only from δ_A after e, and from δ_A
                   after the last time that e's node was cut off from 𝒜
               (b) an aggregate record in 𝒜 preserving the fact of e and the count of its class
                   — only for a windowed class, and owed only from when a deferred class is
               (c) e is itself an entry of 𝕋 — a log entry or an intent — while that entry is retained
               (d) a gap record in 𝒜 naming the class, tenant and interval lost — only where
                   I-A5 lets data go on without a record, or for a windowed or deferred class's window that a crash lost, that
                   the node could not get into 𝒜, or that it had no room for, and never for a tenant in backpressure mode
𝒜 is append-only from its horizon on, and satisfies (D)
the horizon only advances, and not under a hold, nor, for a deferred class, past what is not owed yet; it advances to where the retention of the class has ended, or further for a deferred class while the node's records of the tenant take more room than they may; it is never ahead of the clock, and 𝒜 says where it is, and says no more; and a record leaves 𝒜 only without a hold, and if the tenant's audit pipeline has it or goes without it, if there is one, and what that has it keeps; and that a hold or a pipeline is set or taken away, or that a pipeline goes without a record, is in E_sec
every read of a strict tenant, and every read where reads are switched on, is in E_sec, and so is each change of the switch
a data operation of a tenant in backpressure mode has a record in 𝒜 before it is acknowledged or answered
π_t(𝒜) is complete for t, from the horizon on
π_adm(𝒜) reveals nothing (N) forbids
```

(b) is ADR-057 R2 (`ReplicationBlocked` is sampled); (c) is ADR-057 R1
(`ShardSplit` is not copied into the audit log at the time, because the
log records it). Without them the clause would demand a second record of
facts the truth already holds, with its own drift risk.

**Route (b) is windowed, and says what a crash costs (G40b).** An
aggregate's count is known only when its window closes, so no aggregate
can be in `𝒜` the moment its event happens. (A) holds at all times, so
without a stated window route (b) could be met only by a record written
at once, which is route (a). Three rules follow.
- Only a class the E_sec table marks *windowed* may use (b). For such an
  event, (A) is owed from `δ_A` after it, where `δ_A` is the configured
  aggregation window. Every other class is owed at once.
- A window still open when its writer crashes is never written. Its
  events are then lost, not late. Recovery writes a gap record naming the
  class, the tenant and the interval, in route (d)'s shape, so the *fact*
  of the loss stays recoverable.
- A tenant in backpressure mode gets no such gap. Its open windows must
  survive a crash; recording its events by (a) meets that trivially.

**Deferred classes (G41c, D29b).** A deferred class is recorded by
route (a) only, but its record need not be in `𝒜` before the operation
is acknowledged: it is owed from `δ_A` after the event. That lets the
data-plane hot path acknowledge a request before its audit record is
durable (owner, 2026-12-18). A deferred class gets no aggregate: each
event still has its own record. A window lost to a crash is answered as
for a windowed class, by a gap record in route (d)'s shape, never for a
tenant in backpressure mode, whose records must survive a crash.

**A window that `𝒜` could not take (G48, owner 2026-12-26).** A node whose
shards have their majority on its side of a partition, and the audit group on
the other, goes on answering. No crash happens, and its records cannot reach
`𝒜`. While that lasts, and for `δ_A` after it, a windowed or deferred event is
not owed: the node keeps its record on its own disk, and hands it over when it
can. If it cannot keep it, or the disk is lost, the window becomes a gap, as if
a crash had lost it. This has no bound of its own: a node that is cut off again
and again within `δ_A` owes nothing all the while, and (A) says so. So it has to
be seen by the operator. It ends when the node is taken out of the cluster: a
node that is no member is not cut off, and what it had not handed over becomes a
gap. A tenant for whose records the node has no room is another matter: that
is a gap of this tenant, and excuses nothing that is owed to others.

**In backpressure mode the record comes first (G48).** D29b lets a client be
answered before the record is durable, "never lost for a tenant in backpressure
mode". A record on one node's disk can be lost with the node, and a record that
is made after the effect can be lost between the two. So for such a tenant a
record that the node takes the operation on is in `𝒜` before anything else is
done, the judgement of rights included. How it ended is added later; a record to
which nothing was added says that the end is not known. An operation whose record
cannot get there is refused, whatever its rights are, and had no effect. That refusal is
the one that is not in `E_sec`: it could not be recorded either, by its very cause,
and it says nothing about the tenant's data. It is counted, the state is told to
the operator, and the node writes it to its own disk if it can, so that somebody who
tries the doors meanwhile leaves a trace. The tenant pays with slower operations, as
ADR-009 has it.

**Records have an age (G48, owner 2026-12-26).** Until then clause (A) said
that `𝒜` never loses a record, and one record for each data operation, kept
for ever, is more than a cluster can hold. Now a record is owed until the
horizon passes it, and `A_retention` says when it may: `I-A8`. A retention is
no promise for data-plane records: they go earlier when they take more room
than they may ("whichever comes first"). For the other classes it is one. A
record is never removed before it was owed: else it could vanish without a
trace. (G55: a class that the audit group keeps itself has one horizon for all nodes. Its records age from when the group
took them, so one that waited at a node that was away is there for its full time after it came.) Two things are kept. What leaves was delivered first, where there is a
pipeline (G54: but for what cannot be read, if the tenant's admin has the pipeline
go on without it; that is on record, and the pipeline is told what is missing); and up to when records were removed can be read in `𝒜`, neither more
nor less. So an auditor can tell "nothing happened" from "the record was
removed", which a silent removal would not let them.

**Which reads are recorded (G48, owner 2026-12-26).** Writes, deletes,
renames, creates and refusals are always in `E_sec`. A read, a listing or a
lookup is where the tenant or the namespace has that switched on, and always
for a *strict* tenant: one in backpressure mode, or with a HIPAA tag. So
without the switch (A) says nothing about who read what. To turn the switch, to
set a hold, to change a pipeline and to have it go on without a record are policy
changes, and recorded.

Route (d) for want of room is the one place the specification
deliberately trades a safety clause for progress. The crash-window gap
above trades it, for one windowed class only, for audit volume. `I-A5` (Confirmed) and ADR-009 let data go
on when a tenant's audit export stalls until there is no room for its records: "storage
exhaustion is worse than an auditable gap". The gap is recorded, so the
*fact* that events were lost is recoverable even though the events are
not. A tenant that opts into backpressure gets (A) without route (d),
paid for with throttled writes. (A) is therefore exactly as strong as
each tenant's audit mode, and no stronger.

Route (c) lasts only as long as the entry does. Logs are pruned (`I-L4`)
and shards retired (ADR-034), so **before an entry that is some `e`'s
only record leaves its log, `𝒜` must hold a record of `e`** — which is
what `I-A4` is for (the audit log is a GC consumer) — or a route-(d) gap
record. Since ADR-057 no class is recorded by route (c) alone (G58). Route (c) defers the audit record; it does
not waive it.

**`E_sec`, enumerated.** Every class is pinned to the lemma that
requires it; the set is closed (D13b).

| Class | Required by | Recorded as |
|---|---|---|
| Tenant data-plane operations (S3, NFS, FUSE, native); reads, listings and lookups only where they are switched on or the tenant is strict — **deferred** | `I-NG7`; D29b, G48 | (a) within `δ_A`, once the node can reach `𝒜`; before the effect for a tenant in backpressure mode |
| Lease acquire / release | `I-NG23` | (a) |
| Key lifecycle — rotation, destruction / crypto-shred, post-shred cache wipe, provider configuration and migration | `I-A7` (G34); ADR-057 §1 | (a) |
| Tuning-parameter changes | `I-A6` | (a) |
| Cluster-admin modifications to pools holding tenant data, to the affected tenant's shard | `I-T4c` | (a) |
| Device lifecycle transitions | `I-D2` | (a) |
| Node lifecycle transitions | `I-N6` | (a) |
| Advisory lifecycle, budget breaches, policy violations | `I-WA8` | (a) |
| Policy changes, and policy-enforcement denials other than those of the next two rows | `I-A7` (G34); ADR-057 §1 (`PolicyChange`) | (a) |
| Refusals by a quota, of reads too — **windowed** | `I-A7`, `I-NG7`; G63 | (b) within `δ_A`: who, where, which operation, and how many; (a) for a tenant in backpressure mode |
| Blocked federation replication (`ReplicationBlocked`) — **windowed** | `I-A7` (G34); ADR-057 §1, R2 | (a), or (b) within `δ_A` |
| Cluster-admin access to tenant config, logs or data, and the tenant-admin approval that permits it | `I-A7` (G34) | (a) |
| Shard topology changes — split, merge, map updates | `I-A7` (G34); ADR-057 R1 | (a), at request (ADR-057 R1 rev 4, owner decision 2026-12-21; until then (c), then (a) before the entry is pruned or its shard retired) |

**Outside E_sec, deliberately (G40a, G40d).** Two event kinds that
invariants mention are not in the table, and so (A) does not cover them.
- Advisory hints (`hint-accepted`, `hint-throttled`). `I-WA8` lets them be
  batched and keeps exact per-second counts. That rule is an
  observability obligation, not accountability. A hint acts inside a
  workflow whose lifecycle is already recorded by (a), and the
  policy-violation rejections that matter are lifecycle events.
- Lease renewals. `I-NG23` meters them with a metric and writes no record.
  A renewal extends a grant whose acquire and release are recorded by (a).

Adding either kind back is a spec change (D13b).

**What a policy-enforcement denial is (G44).** A refusal of a request that is
authenticated, authorized and well formed, made because of a policy an
administrator set for a tenant, a namespace or the cluster: a quota, a
compliance tag, a retention hold, a residency rule, a namespace's read-only
flag, a tenant's required `workflow_ref`. A refusal by a quota is not
owed at once: it is a windowed class of its own, kept with the operation records
of `I-NG7`, because a client that is held back asks again and again (G63). Four refusals are not one:
- **A failed identity or authorization check.** Nothing was enforced against a
  permitted request. On the native path `I-NG7` records it as a security
  failure.
- **An operational state:** maintenance mode (`I-O6`), an election, a lost
  quorum, a drain. The refusal is retriable and says when to come back, not
  what is allowed. Entering and leaving maintenance is recorded as the
  administrator's act.
- **A resource limit:** a full pool, or the native stream cap, which `I-NG7`
  records.
- **An internal step that waits,** such as chunk reclamation under a retention
  hold. No request was refused.

A **policy change** is one an administrator makes to a running cluster. The
profile a node is started with is configuration (`I-O10`), not such a change.

This resolves the catalogue's long-deferred "audit event enumeration"
item. It is a **spec** enumeration; which of these the code emits is
ADR-057's and its escalation's concern, not this file's.

### (Z) Authorization — inside a tenant, rights decide

```
q reads k in shard s, is answered from prefix w, and is shown the version of k that δ made
               ⇒  may(who(q), k, {(k, read)}, σ|≤W, N(t'))   for some W with W(s) = w and some t', both recent enough for q, and W for the requests that made δ and the directories above k
δ ∈ I_s ∪ L_s, made by request q
               ⇒  may(who(q), key(δ), need(q), σ|≤W, N(t'))   for some W and some t', both recent enough for q; and rights on the directory of key(δ) too, if δ makes a directory of a name that has something below it at W
list of k after δ  =  the list that δ sets, if it sets one; else the list of k before δ; else, for a new object, the one it inherits; and a δ that sets a list leaves the content of k as it was
q is refused for want of a right  ⇒  ¬ may(who(q), k, need(q), σ|≤W, N(t')) for such W and t', and q is told that k, or the directory above k that refused, is there if who(q) may read it, list its directory or pass through it, and only then
who(q) = i ≠ ⊥  ⇒  the identity provider of q's tenant vouched for i to q's credential, and that had not expired when q began
may(i, k, R, σ, (l, Π))  ⇒  may(i, k, R, σ, (l, none))                        (a policy narrows, it never widens)
```

**Recent enough.** `t'` is at most `δ_Z` before `q` began. `W` covers every
change to `k` and to the directories above it that was acknowledged
before `q` began, and to what is below `k` if `q` makes a directory; for a read of the object surface, before `q` began less the age
that `I-CS2` lets the read have. For a change and for a POSIX read, new content
counts as well: a write that was judged as such makes the object anew if it is gone by
the time the log has it. A read of the object surface is owed only the changes of rights: a
new list, a removal, a directory. `I-CS2` speaks of the log, and a write can be
acknowledged and not yet in it.

(N) separates tenants, and cannot do more: it speaks of a principal without
`K_t`, and D10 gives every workload of `t` that key. So (N) holds of a system in
which everybody in a tenant reads and deletes everything, and until 2026-12-26
that was the system specified (§7 G52). (Z) is the clause inside the tenant.

**An object's list and content come from one prefix.** An answer is judged by
the list in the prefix that it is a projection of. Judged by an older list, it
could show content that was written after the reader had lost access. A reader
served from an older prefix, as (R) permits on the object surface, sees what they
were permitted to see then, and no later content. The directories above can lie
in other shards, each with its own prefix, and those have to be recent enough
too. And they must not be older than the content: whoever closes a directory and
then writes a file in it relies on that order, so a read that shows the file is
judged by a prefix that has the closing. That is why `W` is measured from the
request that made δ as well. The same holds the other way: whoever cleans a file and then
opens its directory relies on that order, so a read that is let in by the opened
directory must not show what the file was before.

**Content does not carry the list.** An overwrite over S3 is acknowledged before
the log orders it (ADR-047), and a change of rights can come between the two. If
the overwrite brought along the list that it saw, it would undo the change. So
the third line: the log keeps the list, and only a request that was judged for it
sets one. Two requests that make the same object at the same time each see none;
the first one's list stands. A write that was judged as new content and finds the
object gone when the log reaches it makes the object anew. Its author had no right
to do that, and could not have done it in either order of the two requests, so they
get no entry as its creator: the list is what is inherited, and nothing else.

**A directory on names that are there.** An S3 name `a/x` does not need a
directory `a`. Whoever makes `a` a directory later, by making or by renaming one,
decides from then on who reaches `a/x`. So it needs the right to change rights
above, and not only the right to add. A file named `a` is no directory and stands
in nobody's way.

**Something else on a directory's name.** A write of `a` can be judged when there is
no directory `a` and reach the log after somebody made one. The directory keeps the name
(`I-Acc7`), and the write counts as replaced by it, as the first of two writes at the same
time does (D1: it applies as the identity, so (R) is content with an answer that knows only the
directory). If it took the name, somebody who may only add would have removed a directory
and opened what it closed. The write stays in the log, and the fold takes it as one that
the directory replaced.

**Without an identity.** Whoever leaves the token out must gain nothing. So a request
without an identity gets what is given to anyone, and every entry that denies applies to
it, since it cannot show that it is not meant. What it may do, every identity of the tenant
may do too (`unidentified_least`). A credential can also leave out the groups: a Kerberos ticket does. Then
what is given to a group is not given, and what is denied to one is denied, so that nothing is gained by it
either (`unknown_groups_least`).

**A refusal has to be true.** Otherwise "there is no such object" could be the
answer to somebody who may read it, against (R), which speaks of the answers that
are given. "It is gone" must not be the answer to a delete that was refused either,
if the requester can go on reading the object. So whoever may read `k`, may see
the entries that it stands among, or may pass through it if it is a directory, is told that they lack the right; everybody
else is told what they would be told if there were no `k`. The same goes for a
directory above it that refused. That a
namespace exists is no secret inside the tenant.

**A change is judged before it is acknowledged, not when the log orders it.** An
S3 write is acknowledged before it is in the log (ADR-047). If the log could
still refuse it for want of a right, an acknowledged write would be lost, against
(D). So the judgement stands at a prefix that covers every change of rights
acknowledged before the request began. A right that is withdrawn while the
request runs may count either way, as if the two had come in either order.

**Two requests at the same time.** Each may be judged as if the other had not
happened yet. So somebody who may add to a directory, and who makes `k` while
somebody else makes it, can end up as the author of the last content of an object
whose list is the other's. They get no right by it.

**Adding where one may not look.** Whoever may add to a directory and not list it
learns that a name is taken when the write is refused. No answer avoids that: if
the name were free, the write would have been taken.

**Not in the model.** A rename is a removal and a creation there. That a file's
list moves with it is in `I-Acc7` and in the tests, not in a proof; nor are objects
without a list, from before there were any, or that a directory keeps its name. An answer
that tells of names or attributes and not of content is no read there: `I-Acc2` asks the
same of it, and a test and no proof stands for that. The reference
execution has a name with a part that is no directory, and none with a closed
directory; what a closed directory does is a theorem about `may`
(`closed_directory`).

**What (Z) does not say.** It is a statement about answers and changes, not
independence as (N) is. Within one tenant, latency, quotas and the space that
deduplication saves can tell one identity of another's activity (D12 (c)). Who
must not have that needs a tenant of their own. It does not speak of the memory of
a compute node either: whoever controls the node that a credential is on acts as
its identity (G36b).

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

**The safety rows T, O, D, R, I, N and A are derived, not judged.**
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
| **D** | I-L2, I-L5, I-CS1, I-K6, I-K21, I-N3 | 6 |
| **R** | I-V2, I-V3, I-V5, I-CS2, I-K9 | 5 |
| **I** | I-L4, I-C2, I-C2b, I-V4 | 4 |
| **N** | I-T1, I-T3, I-K1, I-K2, I-K4, I-K10, I-K15, I-L7, I-Auth1, I-WA5, I-CC12 | 11 |
| **A** | I-A1, I-A2, I-A3, I-A6, I-A7, I-A8, I-T4c, I-D2, I-N6, I-NG7, I-NG23, I-WA8 | 12 |
| **Z** | I-Acc1, I-Acc2, I-Acc3, I-Acc4, I-Acc5, I-Acc7 | 6 |
| **P** | I-L6, I-K12, I-K18, I-O1, I-O9, I-N2, I-N7, I-WA2, I-SE6, I-SF7, I-PN5, I-PN9, I-CC9, I-NG8, I-NG11, I-NG14, I-NG28, I-FUSE-1, I-FUSE-2, I-FUSE-3, I-FUSE-4, I-FUSE-7, I-FUSE-8 | 23 |
| **C** | I-L8, I-NG4, I-K5, I-K11, I-CS3, I-WA1, I-WA9, I-PN2, I-CC8 | 9 |
| **ρ** | I-L9→I-L3, I-CP1→I-X3, I-CP2→I-X3, I-CP3→I-X3, I-CP6→I-X3, I-CP9→I-V2, I-SF5→I-N3, I-NG22→I-V2, I-O5→I-L14, I-T5→I-L1, I-T7→I-L1, I-NG5→I-L16, I-NG10→I-L1, I-NG12→I-L1, I-NG18→I-L16, I-NG24→I-L16, I-C1→I-L5, I-C8→I-L5, I-D1→I-L5, I-D4→I-L5, I-D5→I-L5, I-N4→I-N3, I-N5→I-N3, I-SF3→I-N3, I-SE1→I-C2, I-SE2→I-C2, I-SE4→I-C2, I-CP-Move→I-X3, I-CP4→I-V2, I-CP5→I-V2, I-CP5b→I-V2, I-NG2→I-V2, I-NG3→I-V5, I-NG6a→I-V2, I-NG6b→I-V2, I-NG16→I-V2, I-CC1→I-V2, I-CC3→I-CS2, I-CC5→I-CS2, I-CC6→I-CS2, I-CC7→I-V2, I-CC11→I-V2, I-CC13→I-V2, I-O8→I-CS1, I-SE3→I-C2, I-A4→I-L4, I-X1→I-T1, I-X2→I-K10, I-T4→I-T3, I-K3→I-L7, I-K8→I-K4, I-K13→I-Auth1, I-K17→I-K4, I-K19→I-T3, I-O2→I-L7, I-O3→I-T3, I-NG1→I-T1, I-NG15→I-T1, I-NG17→I-T1, I-NG20→I-WA5, I-NG21→I-Auth1, I-NG25→I-Auth1, I-WA3→I-WA5, I-WA4→I-WA5, I-WA6→I-WA5, I-WA10→I-WA5, I-WA11→I-WA5, I-WA14→I-T1, I-WA15→I-WA5, I-CC2→I-CC12, I-PN1→I-T1, I-PN3→I-Auth1, I-PN7→I-Auth1, I-Auth5→I-T1, I-NG29→I-T1, I-Acc6→I-Acc2, I-Acc8→I-L7, I-N8→I-K6, I-N9→I-L15, I-N10→I-L5, I-N11→I-V3, I-C10→I-C2 | 82 |
| **Π** | I-L10, I-L11, I-L12, I-L13, I-C3, I-C5, I-D3, I-T2, I-O4, I-O6, I-O7, I-K20, I-Auth2, I-N1, I-WA7, I-WA12, I-WA13, I-WA16, I-WA17, I-WA18, I-WA19, I-SF1, I-SF2, I-SF4, I-SF8, I-CC10, I-PN4, I-PN6, I-PN8, I-NG9, I-NG13, I-NG19, I-NG27, I-FUSE-5, I-FUSE-6, I-TQ1, I-TQ2, I-TQ3, I-TQ4, I-SE5, I-DI1, I-DI2, I-DI3, I-DI4, I-DI5, I-DI6, I-DI7, I-DI8, I-DI9, I-DI10, I-DI12, I-DI13, I-C4, I-C6, I-C7, I-DI11, I-T6, I-SF6, I-A5, I-K7, I-K14, I-K16, I-Auth3, I-Auth4, I-NG6c, I-NG26, I-O10, I-Auth6, I-K22, I-Acc9, I-Acc10, I-L18 | 72 |
<!-- lemma-index:end -->

**52 safety lemmas, 23 progress
lemmas, 9 corollaries, 82 refinements, 72 obligations — 238.** The
derivation needs 34 lemmas for (T)(O)(D)(R)(I)(A). (N) and the `π_adm`
line need 12: the 11 of row N, plus `I-A3`. Among the invariants that
concern confidentiality but are not (N) lemmas, `I-K7` is Ax-C's AEAD
(Π), `I-K14` is an opt-in that D12 (a) prices (Π), and the rest are
refinements of a lemma (N)'s proof uses, deployment choices, or DoS
tunables.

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

## 7. Gaps

The gaps found while stating, re-reading and mechanizing this theorem
(G1 onwards), and how each was resolved, are recorded in
`specs/theorem-gaps.md`. A reference of the form "§7 Gn" points there.
They are provenance, not part of the statement.

## 8. Mechanization

**The theorem is mechanized in three parts:**

- **Proven:** the safety half, from the lemmas.
- **Assumed:** a short list, given below.
- **Stated only:** progress.

`verification/theorem/TheoremMain.lean` holds the one statement:

```
kiseki_safety : ∀ X, AxCsym X.S → SafetyLemmas X.E → NLemmas X.S → ZLemmas X →
                T ∧ O ∧ D ∧ R ∧ I ∧ N ∧ A ∧ A_adm ∧ Z
```

`reference_satisfies_all` shows that some execution in F meets every
hypothesis and every clause.

### Proven

| Part | Where |
|---|---|
| Abstract model (D1–D18), failure model F, and every §4 line, one tagged `def` each. `theorem-sync --final` passes: 32 of 32 lines are stated and none is deferred | `TheoremModel.lean`, `TheoremFailure.lean`, `TheoremClauses.lean`, `TheoremCrypto.lean`, `TheoremAccess.lean` |
| **(T)(O)(D)(R)(I)(A) derived from 34 lemmas** (`safety_from_lemmas`), for every execution, not only the reference's | `TheoremLemmas.lean`, `TheoremDerivation.lean` |
| **(N), both lines, and (A)'s `π_adm` line derived from 12 lemmas** (`clause_N`, `clause_A_adm`, `n_from_lemmas`), symbolically | `TheoremNLemmas.lean`, `TheoremNDerivation.lean` |
| **(Z) derived from 6 lemmas** (`clause_Z`, `z_from_lemmas`). Its last line needs none: a policy narrows by the definition of `may` (`policy_narrows`) | `TheoremZLemmas.lean`, `TheoremZDerivation.lean` |
| **The theorem as one statement** (`kiseki_safety`) | `TheoremMain.lean` |
| Satisfiable: every execution of a reference system in F satisfies (T)–(A) (`reference_satisfies`). The reference meets all 34 + 12 + 6 lemmas (`reference_lemmas`, `ref_NLemmas`, `ref_ZLemmas`). `refX` meets every hypothesis of `kiseki_safety` (`reference_satisfies_all`) | `TheoremSatisfiable.lean`, `TheoremRefLemmas.lean`, `TheoremNReference.lean`, `TheoremMain.lean` |
| Not vacuous (`witness`, `n_witness`). The witness execution acks a write, answers a read with it, prunes past a stalled audit consumer and records the gap, pins, splits a shard, destroys a tenant key, and removes one audit record for its age and one for want of room. Its control plane grows from three voters to four, loses a copy while both sets count, puts one voter in for another, and goes back to three (§7 G78). In its security layer, an outsider without `K_0` sees tenant 0's sealed payload. Two contents differing in that payload are `≈_0` and give the outsider symbolically equal observations, while tenant 0's own workload tells them apart | `TheoremWitness.lean`, `TheoremNReference.lean` |
| **Key derivation** (§7 G37, ADR-003 Rev 2). Knowledge is closed under derivation as well as unwrapping, and `I_K4` requires that deriving a key of `t`'s domain needs a key of `t`'s domain. The reference derives each DEK from the system master key and the object's `K_t`-wrapped secret; its cluster admin holds the master key and still learns nothing (`n_witness`). Under Rev 1's derivation, a DEK from the master key alone, the same execution meets every other (N) lemma and (N) fails (`rev1_breaks_N`, `rev1_other_lemmas`) | `TheoremCrypto.lean`, `TheoremNReference.lean` |
| **Rights** (§7 G52). In the reference one identity makes an object and reads it; another of the same tenant asks for it and is told that there is none (`z_witness`). The same execution in a system that lets everybody through, as the code does today, meets every other lemma of (Z), and (Z) fails (`everybody_breaks_Z`, `open_other_lemmas`) | `TheoremAccess.lean`, `TheoremZReference.lean` |
| **Equality of names** (§7 G45). The reference stores a sealed name and its lookup token for two bindings. Two contents that agree on every other item of D12, one binding a name twice and one binding two names, are told apart by an outsider, so item (d) is declared, not idle (`names_item_is_needed`) | `TheoremCrypto.lean`, `TheoremNReference.lean` |
| Each lemma's docstring is its `invariants.md` row, generated (`gen_lemmas.py --check`). §5's roles are checked against the proofs (`lemma-index.py`) | `gen_lemmas.py`, `verification/lemma-index.py` |
| Protocol modules support the lemmas: **all 10 surviving modules are bridged** (43 bridge theorems), most conditionally on stated hypotheses. Phase 24 step 2 bridges the Anneal units the same way: five `Bridge*Kernel.lean` files prove `I_V4`, `I_CS2`, `I_A2`, `I_K9`, `I_C2`, `I_C2b`, `I_T1`, `I_K15`, `I_CC12`, `I_A1`'s append-only conjunct and three of `I_L4`'s conjuncts from their units' predicates, conditionally (11 more bridge theorems). A bridge maps a module's model into this one and proves an abstract lemma, or a named conjunct of one, *from the module's own theorems* | `verification/theorem/Bridge*.lean`; verdicts in `specs/implementation/enforcement-parity.md` |

Every proved theorem passes the independent `nanoda_bin` replay in
`verify.sh` and uses only `propext` and `Quot.sound`. They are the
`Kiseki.Theorem.*` entries of `REPLAY_DECLS`.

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
- **openraft changes voters as Raft's joint consensus does** (§7 G78).
  While a change is under way, an entry is committed only when a majority of
  the old voters and one of the new voters hold it, and the change ends only
  then. In the model each set has its size at each step (`Cfg.rf`,
  `Cfg.rfOut`) and its own count of copies (`Sys.copies`, `Sys.copiesOut`),
  and `Cfg.quorum` asks for a majority in each, which is no more than Raft
  does: of four voters that become five, three copies are enough if three of
  them are new voters and three are old ones. A change may be of any size, and
  one voter may take another's seat.
  - *When a change begins and ends.* In the model it begins when the entry with
    both sets is **committed**, and ends when the one with the new set alone is
    **appended**. openraft counts by both sets from the append of the first one on
    (0.10.0-alpha.21, `engine/handler/leader_handler/mod.rs:94-99`,
    `engine/handler/replication_handler/mod.rs:64-116`), and then the new set may
    still lack a majority. Until the commit the model speaks of the old set only,
    and that is right: what is committed is on a majority of it, and nobody is
    elected without one. An end that a later leader takes back was none.
  - *What who begins it asks.* Whether a majority of the new voters holds
    everything; and the same again without the node that comes, because F2 allows
    the loss of that node right after the change (`second_question`,
    `replace_needs_the_second_question`).
  - *Not covered.* openraft can go on from two sets that count to a third
    (`membership/membership.rs:293-308`), and no step here does that. It can go back
    to the old set: `TopologyDrainAndMerge` has that step (`undo`), the reference
    has not. Kiseki does neither: who changes voters finishes a change that is
    under way first (`finish_change`) or refuses, and `finish_change` only goes
    forward.
  - *Writes that are acknowledged before they are in the log* (ADR-047) are counted
    by openraft nowhere. While a change is under way Kiseki counts them over both
    sets together. Of three voters that become four, of four that become three, and
    of three with one seat taken over, that is a majority of each set. Of four that
    become five it is not: two of the four old ones and the new one are three of
    five. A drain of two nodes at once gets there. The quorum line of `I-N3` does not
    describe that moment; that such a write is found again rests on the recovery,
    which asks so many voters that it meets them (`round.rs::overlap`), and not on
    this line. `DecoupledAckRaft` has one fixed set of replicas.
    **That holds for one change, and not for two in a row** (review of 2027-01-02):
    a write acknowledged on two of three voters is on two of five after two
    promotions, before any round has run, and F2 lets five lose two. The code
    is wrong there and `I-L18` is right: at most one voter more. See
    `specs/escalations/2027-01-02-two-drains-at-once-lose-an-acknowledged-write.md`.

  Voters have no names in the model. `quorum_meets_each_set` says what the
  numbers mean for voters that have: each majority of either set holds a copy.
  Every drain and every new member of a group relies on
  openraft here.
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
- **What a program was given is out of scope** (D11's client domain). A
  program that read a file, or has one open, keeps the content and the
  name it was given, whatever happens to the key. `I-CC12` covers the
  client's cache: the mount's memory and what the kernel keeps for it. The
  kernel frees pages and names without overwriting them. The same goes for
  the client's stack and for copies that a C library makes. The same goes
  for the key of a chunk that a client was given (ADR-042 §10.1). A client
  that keeps it is outside the theorem: `I_K15` and `I_T3` are assumed of
  it, and do not hold. Unlike content, the key also opens what the nodes
  still hold.
- **Media remanence and backups are out of scope** (G41a). After a shred,
  (N) covers what live nodes and rejoining nodes hold. Data recovered from
  physical media, or from a backup taken before the shred, is not
  covered; only an HSM would close that, and none is in scope.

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
  - The derivation does carry route (b) and (d)'s crash-window gap,
    because `I_A7`'s `ReplicationBlocked` conjunct admits them (G40b,
    G40e). No witness execution exercises either yet.
  - Route (c) and (d)'s log gap appear in no lemma.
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
  that set of executions is not trivial.
- The reference system is **idealized**. Each shard has one logical log,
  and every replica holds exactly that log, so (O)'s no-split-brain line
  holds by construction. Reads answer at the full log, or `unavailable`
  while intents are pending. It shows the clauses can be met. It does not
  show that a replicated system with real quorums meets them, and it says
  nothing about the code.
- F is modelled through its observable effect at this abstraction. F2
  bounds crashes by the copy count, held against the voters of that step, F3 forbids chunk loss, and F7's
  `kmsLoss` is unrestricted. F1, F4, F5 and F6 impose nothing further
  here; `TheoremFailure.lean` says why for each.

What exists outside `verification/theorem/` is weaker in specific ways:

- The Anneal units (`verification/inplace_*`) prove per-function
  contracts against production MIR. Each supports some lemma; none
  states a clause.
- The protocol modules (`verification/protocols/`) prove statements over
  their own small models, and none is connected to the code. Each is
  bridged to this theorem: a bridge supports a named abstract lemma,
  usually under hypotheses it states.
  - The two key bridges (`KeyEnvelopeSeparation`, `AdvisoryIsolation`)
    assume the derivation half of `I_K4`, because neither module models
    key derivation. `KeyEnvelopeSeparation` also assumes `KeyOfOwner`.
  - `HydratorCompactionGap`'s immutable `fullLog` is the ghost log of D2,
    so it bridges to `I_X3`. It has no boundary `b`, so it cannot support
    `I-V1`.
- The coverage figures (`invariant-attribution.py --coverage`) count
  invariants a gated row mentions, not clauses that are proven.

What remains: (P)'s proof, computational soundness for (N), and
enforcement. A lemma the proof does not use belongs in ρ, in Π, or
nowhere (§5).

