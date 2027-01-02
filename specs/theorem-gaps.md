# Theorem gaps — G1 onwards

**What this is.** The record of every place where stating, re-reading or mechanizing `theorem.md` found the theorem, a lemma or a definition wrong, and how each was resolved. It is **provenance, not soll**: the resolved statement lives in `theorem.md`, the rows in `invariants.md`. `theorem.md` and other files cite entries as "§7 Gn"; that section of `theorem.md` is a pointer here.

Not published in the book. New gaps are appended here, in the turn they are found.

---

## Gaps found, and their resolution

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
| G16 | (D) | Durable ciphertext whose key is lost satisfies "nothing acknowledged is lost" | Decryptability line in (D). `I-K6` covers rotation only; no lemma stated that system key material is durable. **Closed by G39a**: `I-K21` is a (D) lemma, and `clause_D` takes it |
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
*Changed 2026-12-24:* it is the name's keyed token now (ADR-033 §6). Without
the tenant's key a token confirms no name; that two entries carry the same
one is D12 (d), declared since G45.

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

### G39 — Phase 23e: what the soll-docs sweep found (2026-12-15)

Found while rewriting the architecture and security pages from the
specs alone. Each was decided by the owner or taken as the default the
owner was shown; see `implementation/enforcement-parity.md` Phase 23e.

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G39a | (D), G16 | No lemma held system key material to the quorum standard, so losing every replica of a key epoch was not a violation of any lemma | New `I-K21`, a (D) lemma. The model gains a `keys` Raft group, `D_truth` its quorum conjunct, and `clause_D` takes `I_K21` |
| G39b | Ax-C, `I-NG25`–`I-NG27` | The RDMA bindings authenticate but do not encrypt their channel, and under the ServerOnly default they would carry plaintext. Ax-C was false for them | New `I-NG29` (ρ → `I-T1`): an RDMA binding carries tenant data only sealed, and ServerOnly responses use an encrypted binding. Ax-C now reads "encrypts its channel or carries tenant data only sealed" |
| G39c | `domain-model.md` §6, `I-K2`, ADR-042 §10 | The domain model put all encryption in the native client; `I-K2` and ADR-042 make the server seal and, by default, decrypt | `I-K2` and ADR-042 hold. The domain model is amended: the server seals every write; TrustedCompute changes reads only |
| G39d | `A-R1`, ADR-044 rev 2 | A-R1 required FIPS-validated modules of every build; the default profile is BLAKE3 | A-R1 is a deployment-profile requirement: regulated deployments run the FIPS profile. Both profiles satisfy Ax-C |
| G39e | `I-L4`, `D_truth`, ADR-040 §D6.2 | `D_truth` requires a transferable base, and the only construction was a deferred sketch | ADR-040 Rev 2 decides it: a shard snapshot carries `κ_s,b` and `b`, installed atomically |
| G39f | `I-Auth1`, `I-Auth3`, client edge | Revocation was specified only on the native path, the S3 and NFS tenant mapping had no invariant, and `I-Auth3`'s "tenant hierarchy" disagreed with `I-NG21`'s pattern | `I-Auth1` rejects revoked certificates on every mTLS listener; new `I-Auth5` (ρ → `I-T1`) attributes every client-edge request to one tenant; `I-Auth3` follows `I-NG21` |
| G39g | `I-A3`, G38 | Admin anonymity read as a confidentiality property, which G38 rules out | `I-A3` is presentation policy above (N) |

### G40 — Phase 24 step 2: what bridging the Anneal units found (2026-12-15)

Found by proving kernel ⇒ lemma bridges
(`implementation/enforcement-parity.md` Phase 24, step 2 record). G40a,
G40b, G40d and G40e were resolved on 2026-12-15 on the owner's go-ahead,
after the second pass below. G40c was resolved in Phase 25 (2026-12-17).

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G40a | `I-WA8`, §4 (A) E_sec table, `Cls` | The `I-WA8` row requires one record per advisory lifecycle event, and lets `hint-accepted` / `hint-throttled` be batched or sampled per second. The E_sec table lumps all advisory events under (a), (b). Lean's `I_WA8 := Recorded E .advisory` demands route (a) for every advisory event, and the model has no class for hint events. A spec-conforming batching implementation falsifies the Lean lemma, and `kiseki-advisory`'s `batched_audit_should_emit` kernel is that implementation | **Resolved 2026-12-15 (owner go-ahead).** Hint events stay outside E_sec. The §4 (A) table's advisory row is now (a) only, a paragraph names hints as outside E_sec deliberately, and the `I-WA8` row says so. `I_WA8` is unchanged (`Recorded E .advisory`). |
| G40b | §4 (A), `A_recoverable` | The prose of (A) says `e ∈ E_sec ⇒ e is recoverable`, with no time bound. Lean's `A_recoverable` requires recoverability at every `t > t₀`, so by the step after the event. An aggregate written at the end of a batching window (`I-WA8`) or a sampling window (ADR-057 R2, route (b)'s own citation) is written later than that, so route (b) as the specs use it cannot meet the Lean clause | **Resolved 2026-12-15 (owner go-ahead).** Route (b) is windowed. Only a class the table marks windowed may use it, owed from `δ_A` after the event. A window lost to a crash is answered by a gap record, never for a tenant in backpressure mode. Lean: `Cls.windowed`, `Cfg.aggWindow`, `Record.windowGap`, `Exec.windowLost` (a window gap counts only with a crash step between the event and the check), `Exec.due` guarding `A_recoverable` / `A_export`, and `WindowedRecorded` replacing `RecordedOrAggregated`. ADR-057 R2 carries an amendment note. |
| G40c | `I-A2`, `I_A2` | The `I-A2` row says a tenant's export carries its events "+ relevant system events". `I_A2` states only that every record of the tenant is in the export. "Relevant" is defined nowhere, and `kiseki-audit`'s `include_in_tenant_export` kernel drops every tenantless event | **Resolved 2026-12-17 (Phase 25).** `invariants.md` defines "relevant system events" as E_sec (2026-12-15), and every model record carries the tenant it concerns, so `I_A2` gains its isolation conjunct: every record in a tenant's export is that tenant's. The reference model meets it; `bridge_I_A2` proves both halves from the kernel under an injective tenant encoding |
| G40d | `I-NG23`, §4 (A) E_sec table, `I_NG23`, `Cls.leaseRenewal` | The `I-NG23` row says `RenewLease` "does NOT emit per-event audit"; a renewal only increments the metric `kiseki_native_lease_renewals_total`. A metric is not `𝒜`: it is not append-only, not in the tenant export, and not durable under (D). The E_sec table nevertheless lists "renewals as aggregates" under `I-NG23` with routes (a), (b), and Lean's `I_NG23` requires `RecordedOrAggregated E .leaseRenewal`. The table cites `I-NG23` as the requirement, and `I-NG23` requires no record, so the table misreads its own source | **Resolved 2026-12-15 (owner go-ahead).** Renewals leave E_sec. The table row is "Lease acquire / release", (a); `I_NG23 := Recorded E .lease`; `Cls.leaseRenewal` is removed; the `I-NG23` row says so. `BridgeNativeGatewaySemantics.bridge_I_NG23` loses its no-renewal hypothesis and holds for every native trace. |
| G40e | `I-A7`, §4 (A) E_sec table, ADR-057 R2 | Found while drafting G40b. `I-A7` (added 2026-12-15 by G34) says "each occurrence" of a policy-enforcement denial is recorded, and Lean's `I_A7` required route (a) for `.policy`. ADR-057 R2 (accepted 2026-12-13) samples `ReplicationBlocked`, which is such a denial, and the table gave the policy row (a), (b). After G40a and G40d, this is route (b)'s only legitimate user | **Resolved 2026-12-15 (owner go-ahead).** The earlier ADR's decision stands. The table splits the row: policy changes and other denials (a); `ReplicationBlocked`, windowed, (a) or (b) within `δ_A`. `Cls.replicationBlocked` is the one windowed class, and `I_A7` gains `WindowedRecorded E .replicationBlocked` as a fifth conjunct. The `I-A7` row says so |

**Second pass on G40a and G40b (2026-12-15).** The first pass framed
`I-WA8` as blocked on a conflict. Reading the texts again:

- **G40a is not a conflict between the row and Lean.** The `I-WA8` row
  has two halves.
  - Lifecycle events, budget breaches and policy-violation rejections
    get "one audit event per occurrence", which is route (a). Lean's
    `I_WA8 := Recorded E .advisory` says exactly that.
  - `hint-accepted` / `hint-throttled` MAY be batched. The E_sec table
    does not enumerate hint events, and E_sec is closed (D13b), so as
    written they are outside (A).
  - The defect is the table's "(a), (b)" on the advisory row. The row
    it cites allows no (b) for lifecycle events.
  - `batched_audit_should_emit` decides only the hint half, so it serves
    no E_sec class. The `I-WA8` obligation row was wrong to call the
    lemma "blocked": the kernel does not serve the lemma, as for `I-L14`
    and `I-K10`.
  - What is open is whether hint events *should* be in E_sec. That is a
    spec decision.
- **G40b is not Lean overstating the prose.** §3 asserts (A) "at all
  times", so `A_recoverable`'s "by every later step" is the faithful
  reading. The first pass's "the prose has no time bound" was wrong.
  - Route (b) as specified is therefore met only by an aggregate written
    at once, which is a per-event record. No windowed aggregate can meet
    it: not ADR-057 R2's `ReplicationBlocked` aggregate, and not the E_sec
    table's lease renewals.
  - **A bound alone does not repair it.** Under F's crashes, an aggregate
    still in memory when its writer crashes is never written. Its events
    are then lost, not late.
  - Any repair must therefore say what happens to an open window on a
    crash. It must either be durable before the window closes, or be
    answered on recovery by a gap record naming the class, the tenant
    and the interval, in route (d)'s shape. Otherwise (A) weakens without
    saying so.

### G41 — the owner's 2026-12-18 decisions on key custody and audit timing

Three decisions from the architect and adversary pass on Phase 26–29's
owed items (`implementation/enforcement-parity.md`, "Owner decisions on
the reviewed items (2026-12-18)") change what the theorem promises. They
are recorded here so the statement and its scope say the same thing.

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G41a | §4 (N) shred line, §8 *Assumed* | The shred line quantifies over every principal, "Kiseki included", after `τ+β`. A principal that reads raw media, or a backup taken before `τ`, can still hold the wrapped tenant root and the KEK that wrapped it: a self-contained system cannot erase physical media remanence or copies outside itself (GH #362; only an HSM closes it, #347, out of scope). As written, the line promised that too | **Resolved 2026-12-19 (D26b, owner, 2026-12-18).** Erasure is guaranteed for key material on live nodes and on a node that rejoins after the shred. Physical media remanence and backups are outside the theorem, stated in §8 *Assumed* and in the prose under (N). Mechanism decided: per-tenant erasable record keys, not snapshot plus log purge. The formula is unchanged; its scope is now stated. Enforcement owed (Phase 26 step 8, #362) |
| G41b | `I-O3`, Ax-K | The node gateway serves many tenants in one process and holds each served tenant's key material while it encrypts or decrypts (`docs/secure/model.md`, "Gateway memory"). Ax-K admits `K_t` only in processes inside `t`'s trust domain, and `I-O3` placed only stream processors there, so the gateway, which every protocol read and write passes through, sat outside Ax-K (GH #364) | **Resolved 2026-12-19 (D26c, owner, 2026-12-18).** The node gateway is inside the trust domain of each tenant it serves, as stream processors are, on condition that its key cache is locked in memory and excluded from core dumps. `I-O3` is amended to say so. Enforcement (2026-12-19, D26c build): the gateway's tenant key cache holds its KEKs and root in `kiseki_crypto::LockedSecret32` (heap-pinned, `mlock`ed, `MADV_DONTDUMP`), and `main` calls `integrity::disable_core_dumps` at boot; a BDD scenario reads the running server's `RLIMIT_CORE`. `mlock` failure only warns (D26c-i owed: refuse to cache, or accept a warning); `lock_memory_pages` (`mlockall`) still has no caller, by choice |
| G41c | §4 (A) E_sec table, `Cls`, `I_NG7` | The table records tenant data-plane operations by route (a), owed at once: the record must be in `𝒜` the step after the event. Recording each operation durably before its acknowledgement costs one audit write per data-plane request on the hot path (D29b) | **Decided 2026-12-18 (D29b, owner): an audit record need not be durable before the client is acknowledged.** Owed: an amendment making the data-plane class *deferred*, meaning its record is owed from `δ_A` after the event by route (a), and a window lost to a crash is answered by a gap record, never for a tenant in backpressure mode. Unlike a windowed class, it gets no aggregate. Lean: `Cls`, `Exec.due`, `Exec.windowLost`, `I_NG7`. Until it lands, code must keep recording data-plane events at once |

### G42 — the adversary pass on the 2026-12-19 D26 invariants

The rows I-K22, I-Auth6 and I-O10 were added for the owner's D26
decisions. An adversary review checked each one against the shipped code
and against §5. Its findings that change what the rows or the theorem
say are recorded here; the build items it found are in
`implementation/enforcement-parity.md` (2026-12-19).

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G42a | (D), §5 role of `I-K22` | The prose of (D) calls destroying `K_t` the one sanctioned exception, but the model never defines "sanctioned": its `destroyKey` label is unconstrained, and `D_decrypt` needs only live keys. An unauthorised destroy loses data while no clause fails. | `I-K22` defines "sanctioned" and stays Π, since no clause's proof uses it and no lemma exists for it to refine. Mechanizing it means constraining `destroyKey` in the model and adding a lemma; owed, not attempted here. |
| G42b | `I-Auth6`, `I-T4`, D10 | `I-T4`'s approvals now need a tenant-admin certificate, so `I-Auth6` defines "tenant admin" inside a ρ→`I-T3` lemma. | Π holds only because D10 models a tenant as one principal. The row says so. If D10 ever splits a tenant into principals, `I-Auth6` becomes ρ→`I-T3`. |
| G42c | `I-O10` | The first wording said a mismatched node "does not run", and that production refuses "a safety rule that dev and test only warn about". In fact a node serves until its watcher sees the recorded profile; whichever node first leads records its own profile, so a dev node can win at bootstrap; an empty key-group report is accepted; and the fixed development master key ran under production. | The row now names its cases. The development key is refused under production (D26c-iii). The bootstrap race and the serve-before-check window are owed (D26c-iv). |

### G45 — equality of object names (2026-12-23)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G45 | D12, `EquivT`, `IdsOk`, `I_L7`, (N) | `I-L7` requires names sealed on a device, and the owner chose lookup by a keyed hash (D26e). The hash shows whoever reads the device that a name in a namespace is used again. Nothing said whether (N) allows that. It is not structure in the sense of G38: "delete `a`, create `a`" and "delete `a`, create `b`" have the same structure and different tokens. The model also had no names: `Term.macId` was allowed of chunks only | **Resolved 2026-12-23 (analyst default; the owner may reverse).** D12 gains item (d): which names within one namespace of `t` are equal. Names of different namespaces and tenants stay unlinkable, because the namespace is part of the MAC's input and the key is the tenant's. In Lean a name is its own reference kind and its own MAC domain, `EquivT` gains `eqn`, `I_L7` covers names, and (N) is proved again. `names_item_is_needed` shows (N) would be false without the item. **Also stated:** a namespace id is an unkeyed hash of the bucket name (UUIDv5) and is a cleartext header, so whoever can guess a bucket name can confirm it. Bucket names are tenant configuration, not payload; a tenant that needs one hidden must not put the secret in it |

### G44 — what a policy-enforcement denial is (2026-12-23)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G44 | §4 (A) E_sec table, `I-A7`, `BridgeNativeGatewaySemantics` | "Policy-enforcement denials" must be recorded, and nothing said which refusals those are. Read widely, every write refused in maintenance mode owes a record; the bridge counted every refusal at the native boundary, failed identity checks included. Read narrowly, a quota refusal could be left out | **Resolved 2026-12-23 (analyst default; the owner may reverse).** Defined in §4 (A): a refusal of a permitted, well-formed request because of a policy an administrator set. Failed identity checks, operational states, resource limits and internal steps are not denials. The bridge's class stays wider and now says so: every rejection is recorded, so the denials among them are. No formula changed |

### G46 — the bound within which a client's cache is wiped (2026-12-24)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G46 | `I-CC12`, `I-CC6`, `β` in (N), `bridge_I_CC12` | `I-CC12` bounded detection by `min(key_health_interval, max_disconnect_seconds)`, 30 s by default. A client that is cut off cannot learn of a shred, and `I-CC6` lets it keep its cache until the disconnect limit, 300 s by default, so no client can meet the smaller bound. The bridge hid this: it assumed that the client sees the destroyed key in time | **Resolved 2026-12-24 (analyst).** The bound is the larger of the two; the kernel, its unit and the bridge follow. The bridge now derives detection from one fact: a healthy answer the client counts was asked for no later than the destroy. A keyserver answered from its own copy, so that fact did not hold when the member was cut off from its group; since the same date it answers only what the group has committed |

### G47 — which way a compliance floor on staleness points (2026-12-24)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G47 | `I-K9`, (R)'s object row, `I_K9`, `effective_staleness_ms` | The rule was `max(view preference, compliance floor)`, in milliseconds of age. A larger age is a weaker promise, so a HIPAA tag (2 s) left a view that preferred 5 s at 5 s, and moved one that preferred 0.5 s to 2 s: the tag could only make reads staler. The row's own words ("non-overridable", "minimum strictness"), `A-T2` ("the strictest wins") and the security documentation ("a floor that a view cannot relax") say the opposite. `max` is right of strictness and wrong of ages | **Resolved 2026-12-24 (analyst default; the owner may reverse).** The bound is `min`, and the preference alone where no tag sets a floor. Changed in the row, (R), the Lean model (`Read.maxAge`, a floor that may be absent), the kernel, its unit and `bridge_I_K9`. (R) and `I_K9` are stronger than before; `witness_staleness` shows that the kernel's rule refuses the old results |

### G48 — records that cannot be stored, and records that grow old (2026-12-28)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G48a | (A) route (d), `DeferredRecorded`, `Exec.windowLost`, `Exec.due`, `I-NG7` | A deferred class's window could be a gap only after a crash, and was owed `δ_A` after the event in any case. A node that is cut off from the audit group, or finds no room for its records, does not crash and goes on answering (D29b). No system that answers before the record is durable could meet the clause. And for a tenant in backpressure mode D29b's "never lost" was not met by a record on one disk, nor by one that is made after the effect | **Resolved 2026-12-28 (owner's answer of 2026-12-26, ADR-009's rule; how, is an analyst default).** Nothing is owed while the node is cut off from `𝒜`, nor for `δ_A` after it. A window that is lost meanwhile may be a gap, and so may one that there was no room for, for that tenant alone. For a tenant in backpressure mode the record is in `𝒜` before the effect; an operation that is refused because that cannot be done is not in `E_sec` |
| G48b | (A), `I-A1`, ADR-009 note D29d-a | "Append-only" and "recoverable" without an end: every record is kept for ever. At one record for each data operation that is 13 to 54 GB a day for one node (measured on synthetic records, compressed) | **Resolved 2026-12-28 (owner, 2026-12-26: "critical events longer, but not all forever", "it must be passed to the configured audit pipeline, then it can be dropped").** The horizon (D13c) and `I-A8`. (A) speaks of what is at or after it. Every class has a retention; data-plane records have a short one and a limit of room |
| G48c | §4 (A) E_sec table, `I-NG7` | Every data operation was in `E_sec`, reads too. Nine of ten operations of a typical load are reads | **Resolved 2026-12-28 (owner, 2026-12-26: "read records as a switch and enforced on strict tenants").** A read is in `E_sec` where it is switched on, and always for a strict tenant. Strict = backpressure mode or a HIPAA tag (analyst default) |

*What the Lean model has:* `Sys.horizon` for each tenant, class and node, `auditHold`, `pipeline`, `readsOn`, `auditFull`, `lastAway` and `piped` (what the pipelines
outside have taken), and the time in a record. `A_retention` and `A_reads` say that `lastAway` changes only by a step of its own (`auditAway`), and a hold, a pipeline and the switch
only by a recorded policy change. `I_A1` allows a record to go only if the horizon passed it (`Kept`). The reference system expires records. The witness execution removes one because it is
old, with a pipeline that has it, and one that is not old because there is no room, after the node was away; in a second execution a tenant in backpressure mode reads where reads are switched on, and the record is there before the answer.

*What it does not have:*
- when a node is cut off and when the room is used up: a system may take the steps `auditAway` and `noRoom` and set `auditFull` at any time. That it does so too early falsifies no lemma, and is for the tests of the code;
- an effect without an answer: the event of a write is its acknowledgement. `A_first` asks for the record before that. That it is there before the *effect* is prose, and is for the tests of the code too;
- a change of a limit: `Cfg.retain` is a constant, so the lower bounds and "counts for later records only" are prose;
- clocks that differ: it has one `now`. `I-A8` says in prose that a horizon is in the node's record time;
- a hold that keeps something in the witness;
- refusals of reads, which are events of their own (`emit`), as before.

*A shard's gap record (`I-A5`) never leaves.* There is one for each time the safety valve opened, so they take no room worth a rule.

*The first version of this was wrong* and the adversary's review found it (2026-12-28): a horizon could pass a record that was not owed yet, so it could vanish without a
trace; "the pipeline has it" was satisfied by a gap record there; one horizon stood for all nodes; and a cut longer than `δ_A` violated the clause whatever the system did. *So was the
second* (a second review, the same day): nothing tied "away", a hold or the switch to a step, so a system without records could meet the clause; one tenant without room excused
what was owed to all others on the node; and a refusal for want of a record had to be recorded. *And the third*: that the record comes first in backpressure mode was prose, and the formula asked for another one.

### G49 — what makes two writes one (2026-12-25)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G49 | (O), `I-L16`, `Delta.idem`, `bridge_I_L16` | "Each acknowledged write appears in `L_s` at most once" did not say when two entries are the same write. The text of (T) named the client's idempotency key for a client's retry. No log checks that key: ADR-042 §8 looks it up before the request gets a sequence, for 5 minutes, on the native surface only (`I-NG5`, Proposed, not built). S3 and NFS have no such key. So the clause promised something that no lemma states and that most surfaces cannot give | **Resolved 2026-12-25 (analyst default; the owner may reverse).** One request is one write, and its identity is its perspective sequence. The log takes a sequence once, for good, whoever sends it again: a new leader, a node that lost an answer, a shard that was split or merged. A request that a client repeats is another write, unless `I-NG5` answers it first. No formula changed: `idem` was abstract, and only its reading is fixed |

### G50 — when an unsynced write may be seen (2026-12-25)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G50 | `I-NG3`, ADR-013, `unfsynced_write_not_visible` | "Visible to readers only after `Fsync` returns `Ok`" forbids what POSIX asks for: a program that writes and then reads the same file has to find its bytes, synced or not. The NFS server, which has the same file layer, stores a file's unsynced writes before it answers a read, a size or an attribute that they change (`I-V2`: no read is answered from what is not in the log) | **Resolved 2026-12-25 (analyst default; the owner may reverse).** A write is visible once it is synced, whoever caused that: the client's `Fsync`, or the server before it answers a request that would show the write. The model does not change: visibility still follows a sync |

### G51 — what attributes an S3 request to its tenant (2026-12-26)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G51 | `I-Auth5`, ADR-023, ADR-058 | The row knew one credential for S3, the access key. Shipped servers take the certificate (`I-T1`'s handshake check), and no access key can be issued. Nor did it say what a listener without TLS may do, where no credential can be trusted | **Resolved 2026-12-26 (analyst default; the owner may reverse).** For S3 either attributes the request: the access key, or else the canonical SAN; if both are there they must name the same tenant. A listener without TLS serves one tenant and is not for production. No formula changes: `I-Auth5` refines `I-T1`, which speaks of the tenant and not of how it is learnt |

### G52 — nobody is told apart inside a tenant (2026-12-26)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G52 | §3, §4 (N), D10, `I-T1`, `I-Auth2`, `I-Auth6`, ADR-013, ADR-014 | No clause and no invariant kept one user of a tenant from the data of another. (N) speaks of principals without the tenant's key, and D10 gives every workload the key. `I-Auth2` made an identity optional and nothing used it. ADR-013 stored owner and mode, and nothing said they are enforced; ADR-014 ruled bucket policies out in favour of an own policy model that nobody had specified. The theorem was true of a system that is open to everybody inside a tenant | **Resolved 2026-12-26 (owner).** New clause (Z), definitions D16–D18, family `I-Acc`. The owner decided: identities come from the tenant's provider and decide about access; an unidentified request may do nothing unless the tenant's admin grants it; one list in the manner of NFSv4 for all protocols; a bucket policy narrows and is asked by every protocol; a tenant's admin manages rights and does not read everything. *Analyst defaults, the owner may reverse:* a change is judged at admission and not by the log, because (D) forbids refusing an acknowledged write; every directory above a file has to let the requester through, over S3 too, because `chmod 700` on a directory is how people protect what is in it; an entry for every identity leaves the unidentified out, unlike `EVERYONE@` in NFSv4; the times in `I-Acc9`; a namespace's own list counts like its policy, within `δ_Z`; that a namespace exists is no secret inside the tenant. *Found by stating it in Lean, and mended in the text:* (a) the first draft judged a request by one prefix of one shard, and a directory can lie in another shard than the file, so a directory that refuses would have been passed over; (b) nothing said that an overwrite leaves the list alone, and one that is acknowledged before the log orders it would have undone a change of rights that came between; (c) nothing said that a refusal is true, so "there is no such object" was a permitted answer to somebody who may read it; (d) the rights needed were said of one object, and making one needs a right on its directory. `I-T1`'s "no delegation tokens" stands: a key derived from a login token acts in the tenant whose provider issued the token and cannot be handed to another tenant |

**Two definitions of G52 made exact (2026-12-28, found by the review of `bridge_I_Acc5` and `bridge_I_Acc3`).**
(a) `mayKnow` asked the policy for `list` about the object. `I-Acc5` says "may list the directory that it is in", and the code
asks about that directory's name. D18 and `AccExec.mayKnow` say the same now. With the old definition a policy that hides the names in
a directory, and nothing else, made a correct "there is no such object" a violation. (b) The tenant's admin may name an object that never
had a name (`I-Acc10`), and `need` had no such request. It is a change of rights now (`Ask.name`): it decides who reaches the object. The
code was right in both cases and did not change.

### G53 — whose a workflow is (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G53 | `I-WA3`, `I-WA5`, `I-WA7`, `I-WA10`, `I-WA17`, `I-Auth3` | The rows of the advisory service speak of the *workload* that a caller's certificate names. `I-Auth3` says that no certificate names one: workloads are not encoded below the tenant. So nothing could check them as they were written, and nothing did: every workflow was everybody's | **Resolved 2026-12-29 (analyst default; the owner may reverse).** As long as no credential of the advisory service names a workload, the tenant stands for it in these rows. Between tenants they hold as written. Inside a tenant, whoever has a workflow's reference can use it, and the tenant's budgets are shared by its workloads. To tell them apart, the advisory service would have to take the token identities of ADR-059, as the native API does; it does not yet. The five rows say so (`I-WA17` too) |

### G54 — a record that the pipeline can never have (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G54 | (A) `A_retention`, `I-A8` | "Only when the tenant's audit pipeline has confirmed this very record" has no answer for a record that cannot be read any more, as when more copies of a segment were lost than the failure model allows. The receiver can never confirm it, so nothing after it at that node would ever leave, and in the end the tenant would have no room for new records | **Resolved 2026-12-29 (analyst default; the owner may reverse).** The tenant's admin, and nobody else, can have the pipeline go on without such a segment. That is a policy change, on record before it happens, and the receiver gets a note in the place of the records, with their number and times. The kernel is unchanged: what was given up counts as confirmed. In Lean: `Sys.givenUp`, the step `giveUp`, and `A_retention` lets a record go that the pipeline has *or goes without* |

### G55 — the horizon of records that the audit group keeps itself (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G55 | (A) `A_retention`, `I-A8` | The row gave every class a horizon for each node, in that node's time, which does not pass what the node has handed over. That fits the segments of data-plane records, which nodes write. The other classes are in one stream of the group for each tenant: no node hands over a time up to which they are complete, and a node that is away for ever would have kept everybody's records for ever | **Resolved 2026-12-29 (analyst default; the owner may reverse).** Those classes have one horizon for all nodes, in the time at which the group took a record. That is never before the event, so nothing leaves early, and what was brought late stays longer. That a limit counts for records "made" after it was set means for them "taken" after that. In Lean the part of `A_retention` about a node that was away is for the deferred class only, which is the data-plane one; that no horizon comes nearer to now than `δ_A` holds for all |

### G56 — the order of a device's states (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G56 | `I-D2` | The row wrote one chain, Healthy → Degraded → Evacuating → Failed → Removed. Read as an order it lets a failed device be given up without an evacuation, which `I-D5` forbids, and has no way back to Healthy, which `I-D3` has. The proven `device_transition_valid` never followed it (escalation of 2026-12-16, item 2) | **Resolved 2026-12-29 (analyst default; the owner may reverse).** The row names the states and the one way to Removed, which is from Evacuating. What it asks for is unchanged: every transition is on record. The kernel is unchanged |

### G57 — where the counts of hints go (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G57 | `I-WA8` | "Exact counts of accepted and throttled hints per second per workflow are preserved" did not say where. As events of the audit log they would share its 1000 a second of a node (D32b) with what must not be lost, and one tenant with many workflows could use that up. Nothing wrote them, and `batched_audit_should_emit` had no caller | **Resolved 2026-12-29 (analyst default; the owner may reverse).** They are records of the tenant's operations, as `I-NG7`'s are: its admin reads them, they go through its pipeline, and they leave with the others (`I-A8`). The three outcomes stand for `rejection_reason`. The framed TCP stream names no workflow, so its hints are counted by tenant only; before, the row promised more than its messages say. If there is no room for a record, or the node dies within the second, the log says of which node and time records are missing, as for every such record. No clause changes: hints stay outside E_sec (G40a) |

### G58 — what waits for a tenant's audit export (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G58 | `I-A5`, `I-L4` | Both rows let the GC of a shard wait up to 24 hours for a tenant's audit export, and then go on with a gap. That is from the time when audit records were to be made from the delta log. Nothing reads a delta for the audit log any more: they are made before the effect (`I-A7`, ADR-057 R1), or for data operations by the node that served them, with a gap record for what is lost (`I-NG7`), and the export has a rule of its own since G48 and G54. So no GC ever waited, there was no valve to open, and the proven functions of the valve and of the wait had no caller | **Resolved 2026-12-29 (analyst default; the owner may reverse).** `I-A5` says what holds: data does not wait for the export; what the receiver has not got stays as long as there is room; without room there is a gap that is on record. `I-L4` says why the audit log is a consumer that has always advanced. `I-A4` says so too. No formula changed; route (d) of (A) is named by what `I-A5` allows, and no longer by the valve. `audit_consumer_allows_delta_gc` and `safety_valve_proceeds_with_gap` leave the proofs |

### G59 — the answers of a mount's requests (2026-12-29)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G59 | `I-FUSE-3`, `I-FUSE-7` | `I-FUSE-3` let the session thread wait for the task that has the answer. libfuse has ten threads at most, so ten requests that wait for a server would keep a mount from answering an eleventh, also one that needs no server. That is what the bridge is there to prevent, and `I-FUSE-7`'s 1024 requests at a time could never be reached. `I-FUSE-7` refused the one after with `EAGAIN`. For a file that means that it is non-blocking, and some programs then take what they have for the whole of it | **Resolved 2026-12-29 (analyst default; the owner may reverse).** The task answers, and no thread waits. The limit on the time, the refusal to give a reply token to a task in another way, and the answer to one that is given up (`I-FUSE-4`) stay as they were. The one beyond the limit is refused with `EIO`. Both are progress invariants; no clause and no proof changes |

### G60 — when a small object's bytes leave (2026-12-30)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G60 | `I-SF6` | The row let the bytes of a small object go with the delta that brought them. The delta leaves the log when all have applied it (`I-L4`), and the object lives on, so a system that did what the row says would lose it (`I-C2`). The code did not do it: it deleted a delta's own payloads only, and small objects' bytes never. So each deleted small object stayed on every member of its shard for good, and an epoch of the system key could never be retired (ADR-003 Rev 3) | **Resolved 2026-12-30 (architect default; the owner may reverse).** The bytes leave when no row, read pin or entry not applied yet needs them, and there is no hold. ADR-030's amendment says how a node finds out. A refinement of `I-C2`; no clause and no proof changes |

### G61 — what compression shows (2026-12-30)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G61 | D12 (a) | It said that lengths are declassified "except where `I-K14` padding applies", as if the filling took lengths out of what is shown. It is the other way round: without compression the length of a chunk is that of the piece, and with it the length depends on what is in the piece, in steps of 4096 bytes. So the line promised a tenant that compresses more than anything keeps | **Resolved 2026-12-30 (analyst).** D12 (a) says that for such a tenant the chunk is the compressed piece, and its length a function of content, and that the length of the piece is shown as well: the row of an object has it. `I-T1` says the same now. `A-T-3` accepted it before. No clause or proof changes: in the model a chunk's plaintext is what is sealed, and `≈_t` asks that its length agrees |

### G62 — a quota for each workload (2026-12-30)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G62 | `I-T2` | It bounds a tenant "at org and workload levels". No credential names a workload (`I-Auth3`, G53), so no request can be counted for one | **Resolved 2026-12-30 (analyst default; the owner may reverse).** The tenant's level holds as written: a ceiling by the cluster's admin, and what the tenant's admin sets below it. Below the tenant a bucket stands for a workload, for capacity only. A quota for a project or a workload stays refused until something names one. ADR-025, amendment of 2026-12-30 |

### G63 — how a refusal by a quota is recorded (2026-12-30)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G63 | §4 (A), `I-A7`, `I-NG7` | A denial by a quota is among the events that are on record before their effect. It is decided for each request, and a client that is held back asks again and again: an entry in the audit log for each, before each answer, would let a tenant fill that log and slow all others | **Resolved 2026-12-30 (analyst default; the owner may reverse).** Refusals by a quota are a windowed class (route (b)): each time that a node writes its operation records, one for each principal, identity, namespace and operation that was refused, with the number, also of reads, among the tenant's operation records, as hints are counted (G57). A first version had a record for each; the design review found that a client that is held back would then push its tenant's older records out and use up the room of others. A tenant in backpressure mode has a record for each, as for all it does. A change of a quota stays an event of `I-A7` that is recorded at once |

### G64 — what makes a shard too large, and when a namespace has too few (2026-12-31)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G64 | `I-L6`, `I-L11`, `I-L13`, `I-O6` | (a) `I-L6` bounds the "delta count" of a shard. The log counts every entry that it ever took, and keeps few. By the first a shard that is small, and written over often, is split again and again, and by the second a large one never. (b) `I-L11` asks for 1.5 shards a node for each namespace. A bucket that is made by its first use has one shard, so each empty bucket would get 64 Raft groups on each of a hundred nodes (`A6`: thousands of them are not known to be bearable). (c) `I-O6` lets nothing begin in maintenance, and `I-L11` "MUST NOT" be missed. (d) `I-L8` has a rename between two shards fail with `EXDEV`. A split that nobody asked for would make renames fail that worked before | **Resolved 2026-12-31** (c by the owner, 2026-12-30; a and b analyst defaults that the owner may reverse). (a) The count is of rows, the bytes are those of small objects, both the shard's part of its namespace's, and the throughput is an average over a window. (b) `I-L11` holds from 100,000 rows on, and up to 256 shards in the cluster and 128 of a tenant. (c) Maintenance goes first. (d) A namespace that is used as a file system is not split by itself, until renames work across shards; analyst default. All are policy or progress: no clause and no proof changes. ADR-033 §3b |

### G65 — what goes on in maintenance (2026-12-31)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G65 | `I-O6` | "No new triggers fire from any source" also forbids the repair of a chunk that has just lost a copy, a drain or the removal of a disk, for which maintenance is often declared, and the ageing of the audit log, which would then reach its ceiling and by `I-A8` stop the reads. And "write commands are rejected" does not say what happens to writes that were acknowledged, or held for a client, and are not in the log yet. If those were refused, nobody could read such a file until the maintenance is over (`I-V2`), and a node that has not heard of the setting is not mentioned | **Resolved 2026-12-31**, analyst default that the owner may reverse. Read-only is said of what clients write from then on. What was taken before is stored. Repair, what an admin starts for a node or a disk, the logs' own upkeep, the audit log, and keys and rights go on. A node that has not confirmed its copy of the control plane for 60 seconds refuses writes. It is a policy obligation: no clause and no proof changes. ADR-025, amendment of 2026-12-31 |

### G66 — which shards are merged by themselves (2026-12-31)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G66 | `I-L13` | "Two adjacent shards … **are merged** when" the load is low and the ratio holds. By that a merge would have to begin while a node is away that must agree (or the emptied shard stays open), in a namespace whose programs rely on renames across its files (`I-L8`), for a shard whose rows would hold up readers for a long time, and in turn with splits for one name that is always written | **Resolved 2026-12-31 (architect default).** The row names what holds a merge back. Nothing is lost by waiting: a merge saves the cost of an open shard, and an admin can ask for one. ADR-034 §4a |

### G67 — what a tenant's admin may choose without bounds (2026-12-31)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G67 | `I-L10` | "tenant admin may override per namespace within admin-defined min/max" does not say what holds where no min and max are defined. Read as "anything", any tenant could have 64 Raft groups on every node for each empty bucket. And the row gives every namespace the default number, also one that a client makes by the way | **Resolved 2026-12-31 (architect default).** Without bounds there is nothing to choose. A namespace that a client makes begins with one shard and gets more by `I-L6` and `I-L11`, unless it is used as a file system. ADR-033 §1a |

### G68 — what a client's cache may go by (2026-12-31)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G68 | `I-CC1`, `I-CC2`, `I-CC3`, `I-CC5`, `I-CC6`, `I-CC9`, `I-CC11`, (N) | The rows were written for a client that knows chunk ids. No client does, and none can check a keyed one. `I-CC3` and `I-CC5` let a file show an old state for 5 s, and `I-CC11` a staged one for ever. `I-V3` lets no `open` on a mount do so. `I-CC9` rests on a policy that was kept on disk | **Resolved 2026-12-31 (analyst; the part on `I-CC11` is put to the owner).** What is kept is a part of one version of a file, whose hash the client checked. An `open` always asks, and the time in `I-CC3` bounds only what a file shows that stays open. A staged copy counts while it is the current version. What is on the disk is sealed under a key in memory, so to forget the key is the wipe. `I-V3` is a safety lemma and these are refinements, so they give way. ADR-031 §12 |

### G69 — a tenant key that Kiseki does not have alone (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G69 | Ax-K, `I-K11`, `I-K16`–`I-K20`, `I-K22`, `I-CC12`, `I-Auth6` | The rows speak of a provider that wraps each object's secret, and nothing of the kind was ever in the running system. They leave open who may set a provider, what a tenant is that has keys before it says which, and what is destroyed when a tenant destroys its own key. `I-K22` says that there are two ways to destroy a tenant's keys, and a provider is a third. `I-CC12` has a client notice within 30 s, but a deleted key and a dead network look alike (C3) | **Resolved 2027-01-01 (analyst).** `K_t` is derived from a half in the tenant key group and a share that only the provider can unwrap. Neither alone is a tenant key, so a share that another tenant's provider sees is none either (`I-T1`, `I-T3`). Only the tenant's admin says which provider. The rows say what holds for such a tenant; for all others nothing changes. ADR-028, "As built" |

### G70 — who gets a chunk's key (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G70 | `I-K4`, `I-K5`, `I-NG6a`, `I-NG6c`, `I-NG7`, `I-NG15`, `I-NG29`, `I-CC1`, §8 | ADR-042 §10 had a client derive a chunk's key from `sys_key` and the tenant's KEK. No client holds a KEK, and since ADR-059 two users of a tenant do not have the same rights, so the KEK would open what one of them may not read. `I-NG6c` had one request set both flags, so whoever runs the cluster could give up the tenant's shred. `I-NG6a`'s ticket protects nothing. `I-NG29` lets a sealed answer go over RDMA, also one with its keys. `I-K5` knows no exception | **Resolved 2027-01-01 (owner for the kind of key, HIPAA and the two flags; analyst and architect for the rest).** A client gets the DEK of each chunk that it may read, in the same answer, and no other key. The tenant's admin gives the shred up first, then a cluster admin turns the mode on. Not where HIPAA applies, and not for a tenant with a key of its own. `I-K5` and §8 say what a client that keeps a key can open. Clause (N) stays: a client that drops its keys is in it. ADR-042 §10.1 |

### G71 — a link without TLS that carries sealed pieces (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G71 | Ax-C, `I-K5`, `I-K13`, `I-Auth1`, `I-Auth5`, `I-NG7`, `I-NG25`, `I-NG26`, `I-NG29` | The rows let sealed pieces go over cxi alone, and nothing said how a client gets their keys, how it knows that a piece is the one it asked for, or what the node serves after the envelope. That a piece opens does not show it: everybody who may read an object may have the keys of its chunks, and with the key one can make another ciphertext that opens with the same nonce and tag. The filter of nonces lets an envelope that somebody saw be used once at every other node. A source that is an address alone lets anybody on a shared host shut out all others there | **Resolved 2027-01-01 (architect; the owner decided that the proof of the tenant and its limits are built apart from the network card).** The keys come first, over TLS, with a ticket and a seal over each ciphertext under a key made for that one answer. The ticket is the envelope's nonce: one node knows it, for one tenant, once, for 10 s. A source is an address and the tenant of the ticket, and who has no ticket is none. Such a link has no forward secrecy, and `I-K5` says so. Every link that is built so counts as an RDMA binding for `I-NG29`, also one over TCP. ADR-056 |

### G72 — whose disks say what a log takes (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G72 | `I-SF1`, `I-SF2`, `I-SF8` | The rows are from when a shard's members were its voters. Every node has every shard now, most without a vote (ADR-026, stage 1), and keeps the small objects that are in the log (`I-SF5`). The disk of a node that does not vote could fill up, past the hard limit too, and no threshold fell. `I-SF2` has no such exception | **Resolved 2027-01-01 (analyst).** The disks of all members count. ADR-030 §3 had it both ways: "all nodes hosting that shard" in its text, the voters in its formula |

### G73 — a cancelled drain's replacements can move later (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G73 | `I-N7` | It said that the replacements of a cancelled drain remain in their new placements. Read as for ever it forbids the placement changes of `I-SF4`, which ADR-030 now begins by themselves. What it is about is that the cancellation itself rolls nothing back. | Analyst: they remain **until a later placement change moves them**. `I-N7` belongs to (P), and no clause or proof uses the sentence. |

### G74 — a hold that a tag makes is not one of the fence (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G74 | `I-C2b` | "While a retention hold is active" had one meaning: a record that an admin sets, and that closes the fence of every node (ADR-051 rev 2). ADR-010 §2 has a hold that follows from a tag. As one of the fence it would stop all reclaim of the cluster for as long as one bucket has the tag, which is for good | **Resolved 2027-01-01 (analyst; the owner had decided that these holds are built, D26a-vi).** Such a hold keeps the references of what it covers, and `I-C2` the chunks. The formula of the lemma speaks of `held`, which is the fence's hold, and stays as it is: nothing is freed under it. That what a tag covers keeps its references is a claim about rows, with tests and no proof. ADR-010, amendment of 2027-01-01 |

### G75 — who fetches a tenant's audit records, and when nobody does (2027-01-01)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G75 | `I-Auth6`, `I-T4`, `I-A8` | The program that fetches a tenant's audit records had to hold the certificate of the tenant's admin, because the row knew no weaker one. That certificate also shreds the tenant's key and grants rights, and the program runs all the time, unattended. And a pipeline could be turned off by the tenant's admin alone. Once the tenant is gone nobody can do that, and its records stay until its room in the log is full, for good | **Resolved 2027-01-01 (owner).** A third credential that only fetches, confirms and looks. A cluster admin may turn the pipeline of a tenant off once the tenant is gone: its key is destroyed, as the keyservers say, and no receiver has confirmed anything for 7 days (architect default, after a review: two cluster admins can destroy the key of a tenant that says nothing). `I-T4` is not touched, as no data, no record and nothing about the pipeline is shown to the cluster admin. What the records lose is that they wait for the receiver: those past their time, or for which there is no room, leave within minutes, but never under a hold |

### G76 — what the record of an organization is (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G76 | `I-K9`, `I-T1`, glossary "Organization" | "Organization: mandatory" can be read in two ways: that each tenant has to be one, or that the cluster has to have a record of it. The code had records, in the memory of one node, and nothing asked for them. Read the second way, a tenant with a good certificate and no record would have to be refused, and after a restart all were | **Resolved 2027-01-02 (architect default, 2027-01-01).** A tenant exists by its certificate (`I-T1`, `I-Auth3`). The record is a name for cluster admins and the tags that hold from the start (`I-K9`), and the whole cluster keeps it. The name and the tags are one entry of the control plane, so there is never one without the other. Nothing may demand a record. It has no end and no new name: to remove it would stop nothing, and would look as if it did. No lemma, kernel or bridge is touched. ADR-025, amendment of 2027-01-02 |

### G77 — who is in a cluster (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G77 | `I-N1`, `I-N4`, `I-K6`, `I-L11`; ADR-035 "(new) → Active" | Nothing says which nodes a cluster has, who may add one, or what a new one must have before it counts. Each node goes by its own setting. So "every node has answered", on which the destruction of an old key rests, means what one node was started with | **Decided 2027-01-02 (architect; the owner wants nodes to be added before the release), not built.** `I-N8`: a list in the control plane's log, changed by an admin, one node at a time. `I-N10`: what a node holds before it is `Active`. `I-N11`: what it may say until then. `I-L11` and `I-N4` count `Active` nodes. Both new rows are ρ: to `I-K6`, as a node that is not in the list can still have data under the key that is destroyed, and to `I-L5`, as a piece on a node that others do not reach is not stored. ADR-035, amendment of 2027-01-02 |

### G78 — a group whose number of voters changes (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G78 | Ax-F F2; `I-L15`, `I-A1`, `I-K21`, `I-N3`, `I-L4` (each asks for a majority) | The number of voters of a Raft group was a constant of a whole execution in the mechanized model. With three voters it asks for two copies, for ever. Four voters need three. So nothing that was proven covers a control plane or an audit log that grows from three to four, and one that gets a fourth voter which holds nothing met every lemma. A shard changes too: a drain takes it from three voters to four and back, and the bridges for `I-N3` took its size for constant | **Resolved 2027-01-02, in the theorem.** The number of voters is a function of the step, for the new set and, while a change is under way, for the old one. Each set has its own count of copies. Each lemma and clause asks for a majority of the voters at the step that it speaks of, and during a change for one of the old voters too (`Cfg.quorum`). F2 is read the same way. A change may be of any size, also one voter in for another and several at once. It begins when the entry with both sets is committed and ends when the final one is appended (`theorem.md` §8). One that goes back to the old set is a step of `TopologyDrainAndMerge` (`undo`) and not of the reference; one that goes on from two sets to a third is not covered. Kiseki makes neither: `finish_change` ends a change forward before the next one. Each majority of either set holds a copy (`quorum_meets_each_set`). A first version had one number for both sets, and could not see a voter put in for another (`swap_is_seen`). For a group whose voters do not change each statement is the one it was (`Cfg.quorum_const`, `F2_const`). No clause was weakened, and no lemma got a new hypothesis. The reference grows a group and shrinks it, and the witness loses a copy in the middle of it. `TopologyDrainAndMerge` has the steps of a join, of a seat that is taken over in one change, and of a voter that goes, and keeps a majority at each (`stepGrowth_keeps_majority`), bridged to the quorum lines of `I-L15` and `I-A1`; `hollow_growth_breaks_I_L15` is the case that was missed, and `old_set_counts_for_I_L15` the same for the old voters. Writes acknowledged before they are in the log are counted over both sets together while a change is under way, which is no majority of each when four voters become five (§8). The drain from three to four and back is in the class of both `I-N3` bridges (`real_drain_valid`, `real_drain_by_floor`): three copies are what four voters need. Assumed, and now said in `theorem.md` §8: openraft's change of voters is joint consensus. Not resolved here: who may get a vote is not an invariant yet, and no proven function decides it in the control plane or the audit log. Both wait for the review of the join's design (ADR-035) |

### G79 — a piece too many (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G79 | `I-C2`, `I-C2b` | When a chunk's piece has moved to another node the old one stays for ever: `I-C2` speaks of chunks that nothing uses, and no row says when a piece of a used chunk may go. `I-C2b` can be read to forbid it while any hold exists | **Decided 2027-01-02 (architect), not built.** `I-C10` (ρ→`I-C2`): it goes when every shard has said that no row places it, and every piece that is placed was seen. The theorem's `durable` is about the whole chunk, so the bridge needs a statement about pieces. **Owner, 2027-01-02:** it may go while a hold covers the chunk, as the hold keeps the chunk and not a copy too many |

### G80 — where a shard is, and what a node without it says (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G80 | (R), `I-V3`, `I-CS2`, `I-V5`, `I-SF5`, `I-L13`, `I-PN6`; ADR-026 | No row says where a shard is, and none says what a node without it answers. ADR-026 says the first. D28g stage 1 did otherwise, by decision, and no gate would have told if it had not been one. (R) says the second of "a node that cannot serve a prefix", and the evidence of `I-V3`, `I-CS2` and `I-V5` is about reads of the node's own store only | **Decided 2027-01-02 (owner: three nodes; the rest architect), not built.** `I-L18` (Π): three members, and nobody else. It is placement: a fourth copy falsifies no clause, and too few are `I-N3`'s. `I-N11` (ρ→`I-V3`): a node without the shard asks a member or says "unavailable". It is no new lemma of (R): an empty store is the prefix 0, for which "not found" is true, and the floors of `I-V3`, `I-CS2` and `I-V5` forbid that prefix as soon as it matters. Two rows rested on every node having every shard: `I-L13` asked all nodes, and now asks the members; `I-PN6` let only a node with a shard of the bucket issue a layout, and now lets each `Active` one |

### G81 — premises that hold because every node has every shard (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G81 | `I-C2`; `SweepAsksEveryShard` (`BridgeLogShardKernel.lean`), `GcByKernel` (`BridgeReclaimFenceKernel.lean`) | Both bridges *assume* that all shards were asked before a chunk is freed. The sweeps ask the shards that the node has. That is the same only for as long as each node has all. Take the learners away, and used chunks are freed on all their nodes while every proof stays green | **Decided 2027-01-02 (architect), not built.** `I-C2` says who has to be asked, and that silence is no answer. A proven function counts the answers, and the bridge gets its premise from it. It is built before the first learner goes (Phase 32, step 14 before step 18) |

### G82 — a replica that left (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G82 | `I-N3`, `I-L4` | Nothing says what a replica is after its node has left the shard: whether it may answer, when it may be deleted, and whether the log still waits for its view. No replica was ever removed, so nobody had to know | **Decided 2027-01-02 (architect), not built.** `I-N3`: it goes when the change is committed and the members of now are complete, and it answers nothing from then on. `I-L4`: the log does not wait for it, but stays behind what it may still answer from. Neither changes a statement in Lean; `bridge_I_L4_members` keeps its premise about the views that answer, which has to be shown of one that left, too |

### G83 — a reference that is given up twice (2027-01-02)

| ID | Where | Defect | Resolution |
|---|---|---|---|
| G83 | `I-C2`; `RowsCount` (`BridgeLogShardKernel.lean`) | The bridge *assumes* that the count of a chunk is the number of references in the rows. The command that lowers it has no identity, so the log cannot tell a second one of the same removal. The memory of one node keeps it out. Known since 2026-12-22 for two deletes through two nodes (`specs/escalations/2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md` §9) | **Decided 2027-01-02 (architect), not built.** `I-C2`: each reference is given up once. The shard whose log removed the object gives them up, in the order of that log, and the log that counts takes each place once, by a proven function. That closes half of `RowsCount`; that a reference is counted when it is added stays assumed |
