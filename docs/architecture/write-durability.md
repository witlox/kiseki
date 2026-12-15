# Write Durability

This page describes what the design requires of a write, from the client
call to the moment it may be reclaimed: when it may be acknowledged, what
it must then survive, and what proves it. It is drawn from
[the correctness theorem](theorem.md): definitions D2–D7, the failure
model F, and clauses (D), (T) and (I). It describes the **soll**.

How the current build meets these rules (its `fsync` points, mounts,
storage engine, kernel layers and measurements) is on a separate page,
[Write Durability Stack (operational)](../operations/write-durability-stack.md).
That page is not verified against the code. Where it disagrees with this
one, this one states the requirement.

---

## The picture

```mermaid
flowchart LR
    W["Client write<br/>(D14)"]

    subgraph SEAL["Payload"]
        direction TB
        K["Chunk<br/>split by the chunking rule"]
        S["Seal each chunk<br/>DEK = KDF(master key, object secret)<br/>ADR-003 Rev 2"]
        K --> S
    end

    subgraph TRUTH["Shard truth 𝕋_s = (κ_s,b , L_s[b..] , I_s)   — D5"]
        direction TB
        I["Intent set I_s<br/>durable on min_acks ≥ majority<br/>D2b"]
        L["Retained log L_s[b..]<br/>one total order per shard<br/>D2, (O)"]
        B["Base κ_s,b<br/>fold of everything below b<br/>D4"]
        I -->|"incorporation<br/>perspective order"| L
        L -->|"compaction<br/>advance b"| B
    end

    C["Chunk store C<br/>write-once, durable(C)<br/>D7, I-C1"]
    V["Views π_d(σ_s|≤w)<br/>projections, never truth<br/>D9, (T)"]
    A(["ack"])

    W --> K
    S -->|"chunks"| C
    W -->|"delta: header clear,<br/>payload sealed"| I
    C -. "refs durable" .-> A
    I -. "intent durable" .-> A
    TRUTH --> V
    C --> V
```

Solid edges are data. Dotted edges are the two conditions of the
acknowledgement. The views are not part of the truth: each is a
projection of some prefix of it, and each may be rebuilt from it (C1).

---

## When a write may be acknowledged

A write is acknowledged (D14) only once **both** hold (`I-L2`, `I-CS1`):

- **Its delta is durable** on a quorum of the shard's replicas, as an
  intent in `I_s`, with a perspective sequence assigned at ingress. The
  quorum is `min_acks ≥ ⌊RF_s/2⌋ + 1`, a majority of the shard's voters
  (D2b). A smaller quorum would let an acknowledged intent sit only on
  replicas that F2 may lose, or miss the overlap with the recovery
  gather (ADR-047 §4).
- **Every chunk it references is durable** under its pool's durability
  strategy (`I-L5`, `I-C4`).

"Durable" has one meaning throughout, `I-L5`'s: in stable storage, **or**
in page cache on a node whose data is already replicated to N peers per
the pool's durability strategy. Which of the two applies, and how wide
the window of unflushed data may be, is a property of the tier. Each tier
declares its loss window, and no store of that tier may hold acknowledged
but unflushed data older than it (F4, ADR-049 §D4.6).

The acknowledgement does not wait for the write to become visible.
Incorporation moves an intent from `I_s` into `L_s`, in
perspective-sequence order, and only then do reads see it (D5). POSIX
surfaces are the exception: they apply synchronously, so a write through
them is already in `L_s` when acknowledged (ADR-047 Rev-2 F-3).

---

## What durability then requires: clause (D)

| Line of (D) | Meaning | Lean |
|---|---|---|
| `ack(δ,t) ⇒ □(δ ∈ I_s ∨ δ ∈ L_s)` | An acknowledged delta is in the intent set or the **logical** log forever. A later overwrite is not loss; a pruned delta survives in `κ` | `D_ack` |
| `ack(δ,t) ⇒ □(refs(δ) ⊆ durable(C))` | Its chunks stay durable while any composition references them | `D_refs` |
| decryptable until `destroy(K_t)` or F7 | Durable bytes under a lost key are lost data. Destroying `K_t` (crypto-shred) is the one sanctioned exception | `D_decrypt` |
| the truth, and the system key material it needs, is held to the quorum standard and can be restored to full redundancy | Surviving one failure is not enough. F6 lets failures recur without bound, so redundancy must be restorable after each | `D_truth` |

`clause_D` derives all four from the lemmas `I-CS1`, `I-L2`, `I-L3`,
`I-L5`, `I-C2`, `I-V4`, `I-K6`, `I-K21`, `I-N3` and `I-L15`. §5 of the
theorem assigns `I-L2`, `I-L5`, `I-CS1`, `I-K6`, `I-K21` and `I-N3` to
(D); the others are lemmas of (O), (I) and (T) that the proof reuses.

**System key material is part of what must survive.** Durable
ciphertext under a lost key epoch is lost data. `I-K6` keeps every
needed epoch in use through a rotation, and `I-K21` holds those epochs
to the same quorum standard as the truth, in the system key manager's
Raft group (`D_truth`'s third conjunct).

---

## What a write must survive: the failure model

The theorem promises nothing outside F. Inside it, (D) must hold.

| Axiom | What it permits | What durability must withstand |
|---|---|---|
| F1 | Crash-stop and crash-recover; no Byzantine nodes on replication paths | Any node losing volatile state at any moment |
| F2 | Fewer than a quorum of a Raft group's voters lose durable state between repairs | The loss of any minority, which is why `min_acks` is a majority |
| F3 | Fewer chunk fragments lost between repairs than the strategy tolerates | Loss up to the pool's tolerance (`I-C4`) |
| F4 | No whole-cluster correlated power loss inside a tier's flush window, unless `sync_per_write` is set | Power loss outside that window. Inside it, page-cache durability is accepted by declaration |
| F5 | Arbitrary partitions, delays, reordering, duplication, loss | A message that never arrives |
| F6 | Failures recur without bound | A second failure after the first: redundancy must be restorable (`D_truth`) |
| F7 | Permanent loss of a tenant's KMS | Nothing: it is outside (D), and that tenant's data is lost as if shredded |

Quorum loss (beyond F2) and fragment loss beyond tolerance (beyond F3)
are outside F. In those cases the system may become unavailable, and the
theorem does not promise the data.

---

## Reclaiming space without losing anything: (T) and (I)

Durability is only half the requirement. Space must also be reclaimed,
and reclaiming must not take anything that something still needs.

- **Deltas** leave the retained suffix only when every consumer has
  passed them, unexpired pins included, and the base `κ_s,b` covers them
  (`I-L4`). The compaction line of (T) is what makes advancing `b`
  harmless: `fold(κ_b, L[b..]) = fold(κ_b', L[b'..])`. The refinement
  line, the composition store **is** `κ` (`I-X3`), is what makes it true
  of the store and not just of the algebra.
- **Chunks** leave `C` only when nothing references them: no
  composition (`I-C2`), no retention hold (`I-C2b`), and no live pin
  (`I-V4`). The pin condition is needed because a pin can hold an older
  prefix that references a chunk the current state has dropped.

`clause_I` derives (I) from `I-L5`, `I-C2`, `I-C2b`, `I-V4` and `I-L4`.

---

## Below the model

The abstract model has no devices, no tiers, no slabs and no hydrator. The
invariants that govern those are **refinements** (ρ, theorem §5). Each one
states how the implementation meets a named lemma for one mechanism. A
refinement is still a requirement: breaking one can falsify its lemma.

| Mechanism | Refinements → lemma |
|---|---|
| Chunk immutability, device and placement rules | `I-C1`, `I-C8`, `I-D1`, `I-D4`, `I-D5` → `I-L5` |
| Slab compaction and tiering | `I-SE1`, `I-SE2`, `I-SE3`, `I-SE4` → `I-C2` |
| Composition store and hydrator | `I-CP1`, `I-CP2`, `I-CP3`, `I-CP6`, `I-CP-Move` → `I-X3` |
| Node drain, replacement voters | `I-N4`, `I-N5`, `I-SF3` → `I-N3` |
| Operational durability control | `I-O8` → `I-CS1` |

Where each rule is meant to be enforced in code is in
`specs/architecture/enforcement-map.md`. That map is design intent, not
a report.

---

## What is proven

- **Derived in Lean, for every execution:** (D) and (I) from the lemmas
  above (`clause_D`, `clause_I`), as part of `kiseki_safety`. The
  reference execution meets every lemma, and the witness acks a write,
  prunes past a stalled consumer and pins a prefix, so none of this is
  vacuous. See [Formal Verification](formal-verification.md).
- **Supported by protocol modules, through bridges:**
  - `DecoupledAckRaft` supports `I-L3`, `I-L5` and the acknowledgement
    conjunct of `I-CS1`, and shows a majority `min_acks` meets every
    majority quorum.
  - `ChunkRefcountConvergence` supports `I-C2` and `I-C2b`.
  - `SlabCompactorTiering` supports `I-C2` and `I-V4`, and supports
    `I-L5` under its mapping.
  - `HydratorCompactionGap` supports `I-X3`.
  - `TopologyDrainAndMerge` supports `I-N3`.

  Most bridges hold under hypotheses they state.
- **Shard base transfer** is decided (ADR-040 rev 3 §D6.2): a shard
  snapshot carries the base and its boundary `b`, installed atomically,
  so `D_truth`'s "can be restored" has a construction.
- **Assumed:** the lemmas themselves, and F. Whether the shipped code
  meets a lemma is enforcement, which no proof here addresses. Known
  gaps are tracked in `specs/escalations/`.
