/-
  Mechanized Lean 4 distributed protocol proof for Kiseki's decoupled write
  durability, Raft log ordering, multi-chunk composition atomicity, and
  surface-appropriate read visibility (`I-L1`, `I-L2`, `I-L3`, `I-L5`,
  `I-CS1`, `I-NG2`, `I-NG16`, `ADR-047`).

  `I-L1` is stated over per-replica committed logs: a replica installs only
  entries of the committed log, so any two replicas' logs are prefixes of
  one another. Leader election and log repair are not modelled; that the
  committed log is append-only is `I-L3`, proven below.

  `I-L2` is stated over acknowledged intents and crashes. An intent is
  acknowledged only on a quorum of live replicas, and a crash is a step only
  while a quorum survives (`F2`). Every acknowledged intent then stays held
  by a live replica (quorum intersection) and no step drops one except into
  the log.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.DecoupledAckRaft

abbrev ReplicaId := Nat
abbrev WriteId := Nat
abbrev ChunkId := Nat
abbrev CompId := Nat
abbrev SeqNo := Nat

/-- Strict quorum intersection over a finite replica universe `0 ..< numReplicas`:
    given two duplicate-free replica sets `qW` (write ack quorum) and `qR`
    (recovery / leader-election quorum), each containing only valid replicas
    `< numReplicas`, if `numReplicas < qW.length + qR.length` (e.g. `min_acks > N/2`),
    then `qW` and `qR` share at least one honest surviving replica. -/
inductive NoDup : List Nat → Prop where
  | nil : NoDup []
  | cons {x : Nat} {xs : List Nat} : x ∉ xs → NoDup xs → NoDup (x :: xs)

private theorem ite_true {α : Sort _} {c : Prop} [hDec : Decidable c] (h : c) (a b : α) :
    (if c then a else b) = a := by
  cases hDec with
  | isTrue _ => rfl
  | isFalse hn => exact False.elim (hn h)

private theorem ite_false {α : Sort _} {c : Prop} [hDec : Decidable c] (h : ¬ c) (a b : α) :
    (if c then a else b) = b := by
  cases hDec with
  | isTrue hp => exact False.elim (h hp)
  | isFalse _ => rfl

private theorem filter_ne_length_succ {x : Nat} :
    ∀ {l : List Nat}, x ∈ l → NoDup l →
      (l.filter (fun y => decide (y ≠ x))).length + 1 = l.length
  | [], hMem, _ => nomatch hMem
  | y :: ys, hMem, .cons hNotIn hNd => by
    cases Decidable.em (y = x) with
    | inl hEq =>
      subst hEq
      have hDecF : decide (y ≠ y) = false := decide_eq_false (fun h => h rfl)
      have hAllNe : ys.filter (fun z => decide (z ≠ y)) = ys := by
        clear hMem hNd
        induction ys with
        | nil => rfl
        | cons z zs ih =>
          have hZNe : z ≠ y := fun hEqZ => hNotIn (by rw [hEqZ]; exact List.Mem.head _)
          have hRest : y ∉ zs := fun hIn => hNotIn (List.Mem.tail _ hIn)
          simp only [List.filter, decide_eq_true hZNe, ih hRest]
      simp only [List.filter, hDecF, hAllNe, List.length]
    | inr hNe =>
      have hInYs : x ∈ ys := by
        cases hMem with
        | head _ => exact False.elim (hNe rfl)
        | tail _ hT => exact hT
      have ih := filter_ne_length_succ hInYs hNd
      simp only [List.filter, decide_eq_true hNe, List.length]
      exact congrArg Nat.succ ih

/-- Pigeonhole upper bound: any duplicate-free subset of a list `univ` has
    length at most `univ.length`. -/
theorem nodup_sublist_length_le :
    ∀ {s univ : List Nat}, NoDup s → (∀ x, x ∈ s → x ∈ univ) → NoDup univ →
      s.length ≤ univ.length
  | [], _, _, _, _ => Nat.zero_le _
  | x :: xs, univ, .cons hNotIn hNdS, hSub, hNdU => by
    have hxU : x ∈ univ := hSub x (List.Mem.head _)
    let univ' := univ.filter (fun y => decide (y ≠ x))
    have hSub' : ∀ z, z ∈ xs → z ∈ univ' := by
      intro z hz
      have hzU : z ∈ univ := hSub z (List.Mem.tail _ hz)
      have hzNe : z ≠ x := fun hEq => hNotIn (by rw [← hEq]; exact hz)
      exact List.mem_filter.mpr ⟨hzU, decide_eq_true hzNe⟩
    have hNdU' : NoDup univ' := by
      clear hSub hSub' hxU
      induction hNdU with
      | nil => exact NoDup.nil
      | @cons y ys hyNot hNdYs ih =>
        dsimp only [univ'] at ih ⊢
        cases hDec : decide (y ≠ x) with
        | false =>
          simp only [List.filter, hDec]
          exact ih
        | true =>
          simp only [List.filter, hDec]
          refine NoDup.cons ?_ ih
          intro hInF
          exact hyNot (List.mem_filter.mp hInF).1
    have hLenEq : univ'.length + 1 = univ.length := filter_ne_length_succ hxU hNdU
    have ih := nodup_sublist_length_le hNdS hSub' hNdU'
    rw [← hLenEq]
    exact Nat.succ_le_succ ih

/-- Disjoint duplicate-free lists have duplicate-free concatenation. -/
theorem nodup_append_of_disjoint :
    ∀ {a b : List Nat}, NoDup a → NoDup b → (∀ x, x ∈ a → x ∉ b) → NoDup (a ++ b)
  | [], _, _, hNdB, _ => hNdB
  | x :: xs, b, .cons hNotXs hNdXs, hNdB, hDisj => by
    refine NoDup.cons ?_ (nodup_append_of_disjoint hNdXs hNdB (fun z hz => hDisj z (List.Mem.tail _ hz)))
    intro hInApp
    cases List.mem_append.mp hInApp with
    | inl h1 => exact hNotXs h1
    | inr h2 => exact hDisj x (List.Mem.head _) h2

/-- **Quorum Intersection Theorem (`I-L2`, `I-CS1`, `ADR-047`)**:
    If `qW` and `qR` are duplicate-free subsets of a replica universe `univ`
    and `univ.length < qW.length + qR.length`, then `∃ r, r ∈ qW ∧ r ∈ qR`. -/
theorem quorum_intersection_nonempty
    {univ qW qR : List ReplicaId}
    (hNdU : NoDup univ) (hNdW : NoDup qW) (hNdR : NoDup qR)
    (hSubW : ∀ r, r ∈ qW → r ∈ univ)
    (hSubR : ∀ r, r ∈ qR → r ∈ univ)
    (hQuorum : univ.length < qW.length + qR.length) :
    ∃ r : ReplicaId, r ∈ qW ∧ r ∈ qR := by
  -- Constructive scan over `qW` using `List.any` / membership decidability:
  have hFind : ∀ (w : List ReplicaId),
      NoDup w →
      (∀ r, r ∈ w → r ∈ univ) →
      univ.length < w.length + qR.length →
      ∃ r : ReplicaId, r ∈ w ∧ r ∈ qR := by
    intro w hNW hSW hQ
    cases Decidable.em (∃ r, r ∈ w ∧ r ∈ qR) with
    | inl hHit => exact hHit
    | inr hMiss =>
      have hDisj : ∀ x, x ∈ w → x ∉ qR := fun x hxW hxR => hMiss ⟨x, hxW, hxR⟩
      have hNdApp : NoDup (w ++ qR) := nodup_append_of_disjoint hNW hNdR hDisj
      have hSubApp : ∀ x, x ∈ w ++ qR → x ∈ univ := by
        intro x hx
        cases List.mem_append.mp hx with
        | inl h1 => exact hSW x h1
        | inr h2 => exact hSubR x h2
      have hLe := nodup_sublist_length_le hNdApp hSubApp hNdU
      rw [List.length_append] at hLe
      exact False.elim (Nat.not_lt_of_ge hLe hQ)
  exact hFind qW hNdW hSubW hQuorum

/-! ## Decoupled Durability, Log Immutability & All-or-Nothing Visibility -/

structure CompositionDelta where
  compId : CompId
  chunks : List ChunkId
  deriving DecidableEq

structure ShardProtocolState where
  /-- Replica universe for this Raft group. -/
  universeReplicas : List ReplicaId
  /-- Minimum ack quorum threshold (`universeReplicas.length < 2 * minAcks`). -/
  minAcks : Nat
  /-- Per-write durable replica set (`I-L2`, `ADR-047`). -/
  writeDurableOn : WriteId → List ReplicaId
  /-- Per-chunk quorum-durable status (`I-L5`). -/
  chunkDurable : ChunkId → Bool
  /-- Committed total-order Raft delta log (`I-L1`, `I-L3`), index = `seq`. -/
  committedLog : List CompositionDelta
  /-- Synchronously applied POSIX view sequence (`I-NG2`, `I-NG16`). -/
  posixAppliedSeq : SeqNo
  /-- Asynchronously hydrated S3 / Native view sequence (`ADR-047`). -/
  asyncViewSeq : SeqNo
  /-- `L_s^r`: replica `r`'s committed log (`I-L1`). -/
  replicaLog : ReplicaId → List CompositionDelta := fun _ => []
  /-- The replicas that have not crashed (`F2`). -/
  live : List ReplicaId := []
  /-- Acknowledged, not yet incorporated writes, each with the replicas it
      is durable on (`I-L2`, `ADR-047`). -/
  intents : List (CompositionDelta × List ReplicaId) := []

def IsWriteAcked (st : ShardProtocolState) (w : WriteId) : Prop :=
  NoDup (st.writeDurableOn w) ∧
  (∀ r, r ∈ st.writeDurableOn w → r ∈ st.universeReplicas) ∧
  st.minAcks ≤ (st.writeDurableOn w).length

/-- **`I-L2` / `ADR-047` Zero-Lost-Acked-Writes Theorem**:
    Every acknowledged write (`IsWriteAcked st w`) intersects every valid
    recovery / leader-election quorum `qR` of size `≥ st.minAcks` whenever
    `st.universeReplicas.length < 2 * st.minAcks`. -/
theorem acked_write_survives_in_every_recovery_quorum
    (st : ShardProtocolState) (w : WriteId) (qR : List ReplicaId)
    (hNdU : NoDup st.universeReplicas)
    (hMajority : st.universeReplicas.length < st.minAcks + st.minAcks)
    (hAck : IsWriteAcked st w)
    (hNdR : NoDup qR)
    (hSubR : ∀ r, r ∈ qR → r ∈ st.universeReplicas)
    (hCardR : st.minAcks ≤ qR.length) :
    ∃ r : ReplicaId, r ∈ st.writeDurableOn w ∧ r ∈ qR := by
  have hSum : st.universeReplicas.length < (st.writeDurableOn w).length + qR.length :=
    Nat.lt_of_lt_of_le hMajority (Nat.add_le_add hAck.2.2 hCardR)
  exact quorum_intersection_nonempty hNdU hAck.1 hNdR hAck.2.1 hSubR hSum

/-- State invariant for `I-L5` (all-or-nothing composition visibility) and
    `I-L1` / `I-NG16` monotonic view prefixes. -/
def Invariant (st : ShardProtocolState) : Prop :=
  (∀ d : CompositionDelta, d ∈ st.committedLog →
    ∀ cid : ChunkId, cid ∈ d.chunks → st.chunkDurable cid = true) ∧
  st.posixAppliedSeq ≤ st.committedLog.length ∧
  st.asyncViewSeq ≤ st.committedLog.length

inductive ProtocolStep where
  | markChunkDurable (cid : ChunkId)
  | commitDelta (d : CompositionDelta) (syncPosix : Bool)
  | advanceAsyncView
  /-- Replica `r` installs the next entry of the committed log. -/
  | replicate (r : ReplicaId)
  /-- An asynchronous write is acknowledged as an intent durable on `q`. -/
  | ackIntent (d : CompositionDelta) (q : List ReplicaId)
  /-- The oldest intent is incorporated into the committed log. -/
  | incorporateIntent
  /-- Replica `r` crashes. -/
  | crash (r : ReplicaId)

/-- Duplicate-freedom, decidably. -/
def nodupB : List Nat → Bool
  | [] => true
  | x :: xs => !decide (x ∈ xs) && nodupB xs

theorem nodupB_sound : ∀ {l : List Nat}, nodupB l = true → NoDup l
  | [], _ => NoDup.nil
  | x :: xs, h => by
    unfold nodupB at h
    cases hd : decide (x ∈ xs) with
    | true => rw [hd] at h; cases h
    | false =>
      rw [hd] at h
      exact NoDup.cons (of_decide_eq_false hd) (nodupB_sound h)

/-- `I-L2`'s acknowledgement rule: the chunks are durable (`I-L5`) and the
    delta is durable on a quorum of live replicas. -/
def ackOk (st : ShardProtocolState) (d : CompositionDelta) (q : List ReplicaId) : Bool :=
  d.chunks.all st.chunkDurable && nodupB q && q.all (fun r => decide (r ∈ st.live)) &&
    decide (st.minAcks ≤ q.length)

/-- Incorporate the oldest intent, if its chunks are durable. -/
def incorporateHead (st : ShardProtocolState) : ShardProtocolState :=
  match st.intents with
  | [] => st
  | p :: rest =>
    if p.1.chunks.all st.chunkDurable then
      { st with committedLog := st.committedLog ++ [p.1], intents := rest }
    else st

theorem incorporateHead_cases (st : ShardProtocolState) :
    incorporateHead st = st ∨ ∃ p rest, st.intents = p :: rest ∧
      p.1.chunks.all st.chunkDurable = true ∧
      incorporateHead st = { st with committedLog := st.committedLog ++ [p.1], intents := rest } := by
  unfold incorporateHead
  cases hI : st.intents with
  | nil => exact Or.inl rfl
  | cons p rest =>
    cases hAll : p.1.chunks.all st.chunkDurable with
    | false => exact Or.inl (by simp only [hAll]; rfl)
    | true => exact Or.inr ⟨p, rest, rfl, hAll, by simp only [hAll]; rfl⟩

def step (st : ShardProtocolState) (op : ProtocolStep) : ShardProtocolState :=
  match op with
  | .markChunkDurable cid =>
    { st with chunkDurable := fun c => if c = cid then true else st.chunkDurable c }
  | .commitDelta d syncPosix =>
    if d.chunks.all st.chunkDurable then
      let newLog := st.committedLog ++ [d]
      { st with
        committedLog := newLog,
        posixAppliedSeq := if syncPosix then newLog.length else st.posixAppliedSeq }
    else
      st
  | .advanceAsyncView =>
    if st.asyncViewSeq < st.committedLog.length then
      { st with asyncViewSeq := st.asyncViewSeq + 1 }
    else
      st
  | .replicate r =>
    if (st.replicaLog r).length < st.committedLog.length then
      { st with replicaLog := fun x =>
          if x = r then st.committedLog.take ((st.replicaLog r).length + 1) else st.replicaLog x }
    else
      st
  | .ackIntent d q =>
    if ackOk st d q then { st with intents := st.intents ++ [(d, q)] } else st
  | .incorporateIntent => incorporateHead st
  | .crash r =>
    if st.minAcks ≤ (st.live.filter (fun x => decide (x ≠ r))).length then
      { st with live := st.live.filter (fun x => decide (x ≠ r)) }
    else
      st

/-- **`I-L3` Log Immutability Theorem**:
    Once a composition delta `d` is committed at index `i < st.committedLog.length`,
    every subsequent protocol transition preserves `committedLog[i]? = some d`. -/
theorem committed_log_entry_immutable
    (st : ShardProtocolState) (op : ProtocolStep) (i : Nat) (d : CompositionDelta)
    (hAt : st.committedLog[i]? = some d) :
    (step st op).committedLog[i]? = some d := by
  have hLt : i < st.committedLog.length := by
    cases Decidable.em (i < st.committedLog.length) with
    | inl h => exact h
    | inr h =>
      rw [List.getElem?_eq_none (Nat.le_of_not_lt h)] at hAt
      cases hAt
  cases op with
  | markChunkDurable _ => exact hAt
  | advanceAsyncView =>
    dsimp only [step]
    cases Decidable.em (st.asyncViewSeq < st.committedLog.length) with
    | inl h => rw [ite_true h]; exact hAt
    | inr h => rw [ite_false h]; exact hAt
  | commitDelta dNew syncP =>
    dsimp only [step]
    cases hAll : dNew.chunks.all st.chunkDurable with
    | false =>
      rw [ite_false Bool.noConfusion]
      exact hAt
    | true =>
      rw [ite_true rfl]
      dsimp only
      rw [List.getElem?_append_left hLt]
      exact hAt
  | replicate r =>
    dsimp only [step]
    cases Decidable.em ((st.replicaLog r).length < st.committedLog.length) with
    | inl h => rw [ite_true h]; exact hAt
    | inr h => rw [ite_false h]; exact hAt
  | ackIntent dNew q =>
    dsimp only [step]
    cases ackOk st dNew q with
    | false => exact hAt
    | true => exact hAt
  | incorporateIntent =>
    dsimp only [step]
    rcases incorporateHead_cases st with h | ⟨p, rest, _, _, h⟩
    · rw [h]; exact hAt
    · rw [h]; dsimp only; rw [List.getElem?_append_left hLt]; exact hAt
  | crash r =>
    dsimp only [step]
    cases Decidable.em (st.minAcks ≤ (st.live.filter (fun x => decide (x ≠ r))).length) with
    | inl h => rw [ite_true h]; exact hAt
    | inr h => rw [ite_false h]; exact hAt

/-- **`I-L5` All-or-Nothing Multi-Chunk Visibility Inductive Invariance**:
    `Invariant` holds on the empty shard and is preserved by every `ProtocolStep`. -/
theorem step_preserves_invariant
    (st : ShardProtocolState) (op : ProtocolStep) (hInv : Invariant st) :
    Invariant (step st op) := by
  let ⟨hChunks, hPosix, hAsync⟩ := hInv
  cases op with
  | markChunkDurable cid0 =>
    refine ⟨?_, hPosix, hAsync⟩
    intro d hd cid hcid
    dsimp only [step] at hd ⊢
    cases Decidable.em (cid = cid0) with
    | inl hEq => rw [ite_true hEq]
    | inr hNe => rw [ite_false hNe]; exact hChunks d hd cid hcid
  | commitDelta dNew syncP =>
    dsimp only [step]
    cases hAll : dNew.chunks.all st.chunkDurable with
    | false =>
      rw [ite_false Bool.noConfusion]
      exact hInv
    | true =>
      rw [ite_true rfl]
      dsimp only [Invariant]
      refine ⟨?_, ?_, ?_⟩
      · intro d hd cid hcid
        cases List.mem_append.mp hd with
        | inl hOld => exact hChunks d hOld cid hcid
        | inr hSingleton =>
          cases hSingleton with
          | head _ => exact List.all_eq_true.mp hAll cid hcid
          | tail _ hNil => cases hNil
      · rw [List.length_append]
        cases syncP with
        | true => rw [ite_true rfl]; exact Nat.le_refl _
        | false => rw [ite_false Bool.noConfusion]; exact Nat.le_trans hPosix (Nat.le_add_right _ 1)
      · rw [List.length_append]
        exact Nat.le_trans hAsync (Nat.le_add_right _ 1)
  | advanceAsyncView =>
    dsimp only [step]
    cases Decidable.em (st.asyncViewSeq < st.committedLog.length) with
    | inl hLt =>
      rw [ite_true hLt]
      exact ⟨hChunks, hPosix, Nat.succ_le_of_lt hLt⟩
    | inr hGe =>
      rw [ite_false hGe]
      exact hInv
  | replicate r =>
    dsimp only [step]
    cases Decidable.em ((st.replicaLog r).length < st.committedLog.length) with
    | inl h => rw [ite_true h]; exact hInv
    | inr h => rw [ite_false h]; exact hInv
  | ackIntent dNew q =>
    dsimp only [step]
    cases ackOk st dNew q with
    | false => exact hInv
    | true => exact hInv
  | incorporateIntent =>
    dsimp only [step]
    rcases incorporateHead_cases st with h | ⟨p, rest, _, hAll, h⟩
    · rw [h]; exact hInv
    · rw [h]
      refine ⟨?_, ?_, ?_⟩
      · intro d hd cid hcid
        cases List.mem_append.mp hd with
        | inl hOld => exact hChunks d hOld cid hcid
        | inr hSingleton =>
          cases hSingleton with
          | head _ => exact List.all_eq_true.mp hAll cid hcid
          | tail _ hNil => cases hNil
      · show st.posixAppliedSeq ≤ (st.committedLog ++ [p.1]).length
        rw [List.length_append]; exact Nat.le_trans hPosix (Nat.le_add_right _ 1)
      · show st.asyncViewSeq ≤ (st.committedLog ++ [p.1]).length
        rw [List.length_append]; exact Nat.le_trans hAsync (Nat.le_add_right _ 1)
  | crash r =>
    dsimp only [step]
    cases Decidable.em (st.minAcks ≤ (st.live.filter (fun x => decide (x ≠ r))).length) with
    | inl h => rw [ite_true h]; exact hInv
    | inr h => rw [ite_false h]; exact hInv

/-- **`I-NG2` / `I-NG16` Surface-Appropriate POSIX Sync-Apply Visibility**:
    When a POSIX write commits with `syncPosix = true` and all its chunks are
    durable, the returned state immediately satisfies
    `posixAppliedSeq = committedLog.length` (strict read-your-writes). -/
theorem posix_sync_commit_immediately_visible
    (st : ShardProtocolState) (d : CompositionDelta)
    (hDur : d.chunks.all st.chunkDurable = true) :
    let st' := step st (.commitDelta d true)
    st'.posixAppliedSeq = st'.committedLog.length ∧
    d ∈ st'.committedLog := by
  dsimp only [step]
  rw [hDur, ite_true rfl]
  dsimp only
  rw [ite_true rfl]
  exact ⟨rfl, List.mem_append.mpr (Or.inr (List.Mem.head _))⟩

/-! ## `I-L1` and `I-L2`: replicas, intents and crashes -/

/-- The quorum and replica invariant: the quorum configuration is a strict
    majority, a quorum of replicas is live, every intent is durable on a
    quorum with its chunks durable, and every replica's log is a prefix of
    the committed log. -/
def QuorumInv (st : ShardProtocolState) : Prop :=
  NoDup st.universeReplicas ∧
  st.universeReplicas.length < st.minAcks + st.minAcks ∧
  NoDup st.live ∧ (∀ r, r ∈ st.live → r ∈ st.universeReplicas) ∧
  st.minAcks ≤ st.live.length ∧
  (∀ p, p ∈ st.intents → NoDup p.2 ∧ (∀ r, r ∈ p.2 → r ∈ st.universeReplicas) ∧
      st.minAcks ≤ p.2.length ∧ p.1.chunks.all st.chunkDurable = true) ∧
  (∀ r, st.replicaLog r <+: st.committedLog)

theorem nodup_filter (f : Nat → Bool) : ∀ {l : List Nat}, NoDup l → NoDup (l.filter f)
  | [], _ => NoDup.nil
  | x :: xs, .cons hx hxs => by
    cases hf : f x with
    | false =>
      simp only [List.filter, hf]
      exact nodup_filter f hxs
    | true =>
      simp only [List.filter, hf]
      exact NoDup.cons (fun h => hx (List.mem_filter.mp h).1) (nodup_filter f hxs)

/-- Two prefixes of one list are prefixes of one another. -/
theorem prefix_comparable {α : Type} :
    ∀ (a b c : List α), a <+: c → b <+: c → a <+: b ∨ b <+: a
  | [], b, _, _, _ => Or.inl ⟨b, rfl⟩
  | a, [], _, _, _ => Or.inr ⟨a, List.nil_append a⟩
  | x :: xs, y :: ys, c, ⟨u, hu⟩, ⟨v, hv⟩ => by
    cases c with
    | nil => cases hu
    | cons z zs =>
      injection hu with hx hxs
      injection hv with hy hys
      subst hx; subst hy
      cases prefix_comparable xs ys zs ⟨u, hxs⟩ ⟨v, hys⟩ with
      | inl h =>
        obtain ⟨w, hw⟩ := h
        exact Or.inl ⟨w, by rw [List.cons_append, hw]⟩
      | inr h =>
        obtain ⟨w, hw⟩ := h
        exact Or.inr ⟨w, by rw [List.cons_append, hw]⟩

theorem all_mono {l : List ChunkId} {f g : ChunkId → Bool} (h : l.all f = true)
    (hfg : ∀ c, f c = true → g c = true) : l.all g = true :=
  List.all_eq_true.mpr (fun c hc => hfg c (List.all_eq_true.mp h c hc))

/-- `QuorumInv` holds after every step. -/
theorem step_preserves_quorum_invariant
    (st : ShardProtocolState) (op : ProtocolStep) (hQ : QuorumInv st) :
    QuorumInv (step st op) := by
  obtain ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩ := hQ
  cases op with
  | markChunkDurable cid =>
    refine ⟨hNdU, hMaj, hNdL, hSubL, hLen, ?_, hR⟩
    intro p hp
    obtain ⟨h1, h2, h3, h4⟩ := hI p hp
    refine ⟨h1, h2, h3, all_mono h4 ?_⟩
    intro c hc
    show (if c = cid then true else st.chunkDurable c) = true
    cases Decidable.em (c = cid) with
    | inl h => rw [ite_true h]
    | inr h => rw [ite_false h]; exact hc
  | commitDelta d sync =>
    dsimp only [step]
    cases hAll : d.chunks.all st.chunkDurable with
    | false =>
      rw [ite_false Bool.noConfusion]
      exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩
    | true =>
      rw [ite_true rfl]
      exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI,
        fun r => (hR r).trans (List.prefix_append _ _)⟩
  | advanceAsyncView =>
    dsimp only [step]
    cases Decidable.em (st.asyncViewSeq < st.committedLog.length) with
    | inl h => rw [ite_true h]; exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩
    | inr h => rw [ite_false h]; exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩
  | replicate r =>
    dsimp only [step]
    cases Decidable.em ((st.replicaLog r).length < st.committedLog.length) with
    | inl h =>
      rw [ite_true h]
      refine ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, ?_⟩
      intro x
      show (if x = r then st.committedLog.take ((st.replicaLog r).length + 1)
        else st.replicaLog x) <+: st.committedLog
      cases Decidable.em (x = r) with
      | inl hx => rw [ite_true hx]; exact List.take_prefix _ _
      | inr hx => rw [ite_false hx]; exact hR x
    | inr h => rw [ite_false h]; exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩
  | ackIntent d q =>
    dsimp only [step]
    cases hOk : ackOk st d q with
    | false => exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩
    | true =>
      refine ⟨hNdU, hMaj, hNdL, hSubL, hLen, ?_, hR⟩
      have hOk' := hOk
      simp only [ackOk, Bool.and_eq_true, decide_eq_true_eq] at hOk'
      obtain ⟨⟨⟨hCh, hNd⟩, hLive⟩, hQ⟩ := hOk'
      intro p hp
      cases List.mem_append.mp hp with
      | inl hOld => exact hI p hOld
      | inr hNew =>
        cases hNew with
        | head _ =>
          refine ⟨nodupB_sound hNd, ?_, hQ, hCh⟩
          intro r hr
          exact hSubL r (of_decide_eq_true (List.all_eq_true.mp hLive r hr))
        | tail _ hNil => cases hNil
  | incorporateIntent =>
    dsimp only [step]
    rcases incorporateHead_cases st with h | ⟨p, rest, hIs, _, h⟩
    · rw [h]; exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩
    · rw [h]
      refine ⟨hNdU, hMaj, hNdL, hSubL, hLen, ?_, fun r => (hR r).trans (List.prefix_append _ _)⟩
      intro p' hp'
      exact hI p' (by rw [hIs]; exact List.Mem.tail _ hp')
  | crash r =>
    dsimp only [step]
    cases Decidable.em (st.minAcks ≤ (st.live.filter (fun x => decide (x ≠ r))).length) with
    | inl h =>
      rw [ite_true h]
      exact ⟨hNdU, hMaj, nodup_filter _ hNdL,
        fun x hx => hSubL x (List.mem_filter.mp hx).1, h, hI, hR⟩
    | inr h => rw [ite_false h]; exact ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, hR⟩

/-- **`I-L1`: no split-brain.** Any two replicas' committed logs are
    prefixes of one another. -/
theorem replica_logs_prefix_comparable (st : ShardProtocolState) (hQ : QuorumInv st)
    (r r' : ReplicaId) :
    st.replicaLog r <+: st.replicaLog r' ∨ st.replicaLog r' <+: st.replicaLog r :=
  prefix_comparable _ _ _ (hQ.2.2.2.2.2.2 r) (hQ.2.2.2.2.2.2 r')

/-- **`I-L2`, the quorum half.** Every acknowledged intent is held by a live
    replica: its ack quorum and the surviving replicas intersect. This is
    `quorum_intersection_nonempty` acting on the module's own state. -/
theorem acked_intent_held_by_live_replica (st : ShardProtocolState) (hQ : QuorumInv st)
    (p : CompositionDelta × List ReplicaId) (hp : p ∈ st.intents) :
    ∃ r, r ∈ p.2 ∧ r ∈ st.live := by
  obtain ⟨hNdU, hMaj, hNdL, hSubL, hLen, hI, _⟩ := hQ
  obtain ⟨hNdq, hSubq, hLq, _⟩ := hI p hp
  exact quorum_intersection_nonempty hNdU hNdq hNdL hSubq hSubL
    (Nat.lt_of_lt_of_le hMaj (Nat.add_le_add hLq hLen))

/-- **`I-L2`, the step half.** No step drops an acknowledged intent except
    by incorporating it into the committed log. -/
theorem intent_kept_or_logged (st : ShardProtocolState) (op : ProtocolStep)
    (p : CompositionDelta × List ReplicaId) (hp : p ∈ st.intents) :
    p ∈ (step st op).intents ∨ p.1 ∈ (step st op).committedLog := by
  cases op with
  | markChunkDurable _ => exact Or.inl hp
  | commitDelta d _ =>
    dsimp only [step]
    cases d.chunks.all st.chunkDurable with
    | false => exact Or.inl hp
    | true => exact Or.inl hp
  | advanceAsyncView =>
    dsimp only [step]
    cases Decidable.em (st.asyncViewSeq < st.committedLog.length) with
    | inl h => rw [ite_true h]; exact Or.inl hp
    | inr h => rw [ite_false h]; exact Or.inl hp
  | replicate r =>
    dsimp only [step]
    cases Decidable.em ((st.replicaLog r).length < st.committedLog.length) with
    | inl h => rw [ite_true h]; exact Or.inl hp
    | inr h => rw [ite_false h]; exact Or.inl hp
  | ackIntent d q =>
    dsimp only [step]
    cases ackOk st d q with
    | false => exact Or.inl hp
    | true => exact Or.inl (List.mem_append.mpr (Or.inl hp))
  | incorporateIntent =>
    dsimp only [step]
    rcases incorporateHead_cases st with h | ⟨p', rest, hIs, _, h⟩
    · rw [h]; exact Or.inl hp
    · rw [h]
      rw [hIs] at hp
      cases hp with
      | head _ => exact Or.inr (List.mem_append.mpr (Or.inr (List.Mem.head _)))
      | tail _ hr => exact Or.inl hr
  | crash r =>
    dsimp only [step]
    cases Decidable.em (st.minAcks ≤ (st.live.filter (fun x => decide (x ≠ r))).length) with
    | inl h => rw [ite_true h]; exact Or.inl hp
    | inr h => rw [ite_false h]; exact Or.inl hp

/-! ### Witnesses -/

/-- Three replicas, majority two, all live, nothing written. -/
def st3 : ShardProtocolState :=
  { universeReplicas := [0, 1, 2], minAcks := 2, writeDurableOn := fun _ => [],
    chunkDurable := fun _ => true, committedLog := [], posixAppliedSeq := 0,
    asyncViewSeq := 0, live := [0, 1, 2] }

def dW : CompositionDelta := ⟨7, [3]⟩

theorem st3_quorum_invariant : QuorumInv st3 :=
  ⟨NoDup.cons (by decide) (NoDup.cons (by decide) (NoDup.cons (by decide) NoDup.nil)),
   by decide,
   NoDup.cons (by decide) (NoDup.cons (by decide) (NoDup.cons (by decide) NoDup.nil)),
   fun _ h => h, by decide, fun _ h => (by cases h), fun _ => ⟨[], rfl⟩⟩

/-- Not vacuous: a write is acknowledged on `[0, 1]`, replica 0 crashes, the
    intent survives and is incorporated, and replica 1 installs it while
    replica 2 lags. The replicas' logs then differ, and `I-L1` still holds. -/
theorem witness_ack_crash_incorporate_replicate :
    let s1 := step st3 (.ackIntent dW [0, 1])
    let s2 := step s1 (.crash 0)
    let s3 := step s2 .incorporateIntent
    let s4 := step s3 (.replicate 1)
    s1.intents = [(dW, [0, 1])] ∧ s2.live = [1, 2] ∧ s2.intents = [(dW, [0, 1])] ∧
    s3.committedLog = [dW] ∧ s3.intents = [] ∧
    s4.replicaLog 1 = [dW] ∧ s4.replicaLog 2 = [] :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- Counter-model: the quorum rule is what carries `I-L2`. An intent durable
    on one replica — below the quorum `ackOk` requires — has no live holder
    after a crash that `F2` allows. -/
def stLossy : ShardProtocolState :=
  { st3 with intents := [(dW, [0])] }

theorem ack_below_quorum_is_lost :
    ackOk st3 dW [0] = false ∧
    (step stLossy (.crash 0)).live = [1, 2] ∧
    ¬ ∃ r, r ∈ [0] ∧ r ∈ (step stLossy (.crash 0)).live := by
  refine ⟨rfl, rfl, ?_⟩
  intro ⟨r, h0, h12⟩
  have hl : (step stLossy (.crash 0)).live = [1, 2] := rfl
  rw [hl] at h12
  cases h0 with
  | head _ =>
    cases h12 with
    | tail _ h => cases h with
      | tail _ h' => cases h'
  | tail _ h => cases h

end Kiseki.Protocols.DecoupledAckRaft
