/-
  The reference system's invariant, and that every step preserves it inside
  the failure model (Phase 23a).
-/
import TheoremReference

namespace Kiseki.Theorem

/-! ## Simp lemmas for the step function's building blocks -/

@[simp] theorem setShard_shards (S : Sys) (s : ShardId) (f : Shard → Shard) (x : ShardId) :
    (S.setShard s f).shards x = if x = s then f (S.shards x) else S.shards x := rfl
@[simp] theorem setShard_map (S : Sys) s f : (S.setShard s f).map = S.map := rfl
@[simp] theorem setShard_derived (S : Sys) s f : (S.setShard s f).derived = S.derived := rfl
@[simp] theorem setShard_pins (S : Sys) s f : (S.setShard s f).pins = S.pins := rfl
@[simp] theorem setShard_now (S : Sys) s f : (S.setShard s f).now = S.now := rfl
@[simp] theorem setShard_durable (S : Sys) s f : (S.setShard s f).durable = S.durable := rfl
@[simp] theorem setShard_holds (S : Sys) s f : (S.setShard s f).holds = S.holds := rfl
@[simp] theorem setShard_sysKeys (S : Sys) s f : (S.setShard s f).sysKeys = S.sysKeys := rfl
@[simp] theorem setShard_tenantKey (S : Sys) s f : (S.setShard s f).tenantKey = S.tenantKey := rfl
@[simp] theorem setShard_copies (S : Sys) s f : (S.setShard s f).copies = S.copies := rfl
@[simp] theorem setShard_copiesOut (S : Sys) s f : (S.setShard s f).copiesOut = S.copiesOut := rfl
@[simp] theorem setShard_cpLog (S : Sys) s f : (S.setShard s f).cpLog = S.cpLog := rfl
@[simp] theorem setShard_audit (S : Sys) s f : (S.setShard s f).audit = S.audit := rfl

/-! ## The invariant -/

/-- What holds of every shard. -/
structure ShardInv (sh : Shard) : Prop where
  unused : sh.used = false → sh.log = [] ∧ sh.intents = []
  refine : sh.used = true → sh.cstore = sh.kappa
  retired : sh.retired = true → sh.intents = []
  nodup : ((sh.log ++ sh.intents).map Delta.idem).Nodup
  inhFresh : ∀ id ∈ sh.inherited, id ∉ (sh.log ++ sh.intents).map Delta.idem
  replicas : ∀ r ∈ sh.replicas, r = sh.log
  bLen : sh.b ≤ sh.log.length
  auditLen : sh.auditW ≤ sh.log.length
  transferable : sh.transferable = true

/-- What holds of the whole reference system at step `τ`. -/
structure Inv (cfg : Cfg) (τ : Nat) (S : Sys) : Prop where
  shard : ∀ s, ShardInv (S.shards s)
  mapLive : ∀ k, (S.shards (S.map k)).used = true ∧
    (S.shards (S.map k)).retired = false ∧ (S.map k).1 = k.1
  inhLogged : ∀ s, ∀ id ∈ (S.shards s).inherited, ∃ s', id ∈ (S.shards s').log.map Delta.idem
  derived : ∀ X ∈ S.derived, (S.shards X.shard).used = true ∧ (S.shards X.shard).b ≤ X.w ∧
    X.w ≤ (S.shards X.shard).log.length ∧ X.content = (S.shards X.shard).viewAt X.w
  pins : ∀ p ∈ S.pins, (S.shards p.shard).used = true ∧ p.w ≤ (S.shards p.shard).log.length
  chunks : ∀ c, S.refsLive c ∨ S.refsIntent c → S.durable c = true
  copies : ∀ g, cfg.quorum τ g S
  keys : ∀ s, ∀ d ∈ (S.shards s).log ++ (S.shards s).intents,
    S.tenantKey d.key.1 = .live → d.epoch ∈ S.sysKeys

/-! ## Initial state -/

theorem shardInv_default : ShardInv ({} : Shard) where
  unused := fun _ => ⟨rfl, rfl⟩
  refine := fun h => by cases h
  retired := fun h => by cases h
  nodup := List.Pairwise.nil
  inhFresh := fun _ h => by cases h
  replicas := fun _ h => by cases h
  bLen := Nat.le_refl 0
  auditLen := Nat.le_refl 0
  transferable := rfl

theorem shardInv_root : ShardInv ({ used := true, replicas := [[]] } : Shard) where
  unused := fun h => by cases h
  refine := fun _ => rfl
  retired := fun h => by cases h
  nodup := List.Pairwise.nil
  inhFresh := fun _ h => by cases h
  replicas := fun r h => by simp at h; exact h
  bLen := Nat.le_refl 0
  auditLen := Nat.le_refl 0
  transferable := rfl

theorem refsOf_empty (c : ChunkId) : ¬ refsOf State.empty c := by
  rintro ⟨k, d, h, _⟩
  cases h

theorem inv_init (cfg : Cfg) : Inv cfg 0 (sys0 cfg) where
  shard := fun s => by
    unfold sys0; dsimp only
    split
    · exact shardInv_root
    · exact shardInv_default
  mapLive := fun k => by simp [sys0]
  inhLogged := fun s id h => by
    unfold sys0 at h; dsimp only at h
    split at h <;> cases h
  derived := fun _ h => by cases h
  pins := fun _ h => by cases h
  chunks := fun c h => by
    exfalso
    rcases h with ⟨s, w, hl, hr⟩ | ⟨s, d, hd, _⟩
    · rcases hl with ⟨_, _, _⟩ | ⟨p, hp, _⟩
      · apply refsOf_empty c
        have : ((sys0 cfg).shards s).viewAt w = State.empty := by
          unfold sys0 Shard.viewAt; dsimp only
          split <;> simp [fold]
        rw [this] at hr; exact hr
      · cases hp
    · unfold sys0 at hd; dsimp only at hd
      split at hd <;> cases hd
  copies := fun _ => Cfg.quorum_all rfl rfl
  keys := fun s d hd => by
    unfold sys0 at hd; dsimp only at hd
    split at hd <;> cases hd

end Kiseki.Theorem
