/-
  Phase 24 step 2: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_audit_policy_kernel` (`crates/kiseki-audit/src/audit_policy_kernel.rs`).

  The unit's README row claimed `I-A1`..`I-A5`. `I-A4` and `I-A5` are not
  safety lemmas of the theorem. The three that are:
  - `I-A2`: **bridged, conditionally** (`bridge_I_A2`). If the tenant
    export is the filter the kernel decides, every record reaching it
    carries a tenant, and the tenant encoding is injective, the export is
    complete and holds no other tenant's record. `I_A2` states both
    halves since Phase 25 (G40c); `export_no_cross_tenant` is the second
    half on its own.
  - `I-A1`: **one conjunct bridged** (`bridge_I_A1_append_only`). `I_A1`
    is "append-only" ∧ "quorum-durable". The kernel's `next_audit_sequence`
    supports the first, through a sequence-keyed store, and only below
    `u64::MAX`: at the maximum the kernel saturates and returns the tip
    itself (`saturation_reuses_tip`), so a write keyed by it would replace
    the last record. Durability is not the kernel's.
  - `I-A3`: **not supported; claim dropped.** `I_A3` is plaintext
    confinement of audit artifacts. The kernel decides which events the
    admin view shows, by tenancy. A tenantless event can still carry a
    plaintext, and a tenant event need not.

  **G40c, resolved in Phase 25.** `I-A2`'s row says the export holds the
  tenant's events "+ relevant system events"; `invariants.md` defines the
  relevant ones as E_sec (2026-12-15). Every model record carries the
  tenant it concerns, so `I_A2` now states completeness and isolation.
  The kernel excludes every tenantless event (`hasTenant = false → inc =
  false`); production's tenantless system events are outside this map.

  The kernel predicates are restated, byte-identical, under
  `kernel-bridge-sync` markers (see `BridgeViewPinKernel.lean`).
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeAuditPolicyKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_audit_policy_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_audit_policy_kernel u64Max
def u64Max : Nat := 18446744073709551615

-- kernel-bridge-sync: inplace_audit_policy_kernel SatisfiesIA1NextSeq
def SatisfiesIA1NextSeq (tip next : Nat) : Prop :=
  (tip < u64Max → next = tip + 1 ∧ tip < next) ∧
  (tip = u64Max → next = u64Max)

-- kernel-bridge-sync: inplace_audit_policy_kernel SatisfiesIA2Export
def SatisfiesIA2Export
    (hasTenant : Bool) (evHi evLo reqHi reqLo : Nat) (inc : Bool) : Prop :=
  (hasTenant = false → inc = false) ∧
  (inc = true ↔ (hasTenant = true ∧ evHi = reqHi ∧ evLo = reqLo))

/-! ## `I-A1`: append-only, through a sequence-keyed store -/

/-- The production shape: records keyed by sequence number `1..tip`. -/
structure SeqStore where
  entry : Nat → Record
  tip : Nat

/-- The map into the model's audit log. -/
def SeqStore.abs (s : SeqStore) : List Record :=
  (List.range s.tip).map (fun i => s.entry (i + 1))

/-- A write of `r` at sequence `next`. -/
def SeqStore.write (s : SeqStore) (next : Nat) (r : Record) : SeqStore :=
  { entry := fun j => if j = next then r else s.entry j
    tip := max s.tip next }

/-- Below the maximum, a write at the kernel's next sequence appends. -/
theorem write_at_next_appends (s : SeqStore) (next : Nat) (r : Record)
    (hk : SatisfiesIA1NextSeq s.tip next) (hlt : s.tip < u64Max) :
    (s.write next r).abs = s.abs ++ [r] := by
  obtain ⟨hn, _⟩ := hk.1 hlt
  subst hn
  unfold SeqStore.abs SeqStore.write
  simp only [Nat.max_def, Nat.le_succ, ite_true]
  rw [List.range_succ, List.map_append]
  congr 1
  · apply List.map_congr_left
    intro i hi
    have : i < s.tip := List.mem_range.mp hi
    simp only [Nat.add_right_cancel_iff]
    simp [Nat.ne_of_lt this]
  · simp

/-- At the maximum the kernel returns the tip itself. -/
theorem saturation_reuses_tip (next : Nat) (hk : SatisfiesIA1NextSeq u64Max next) :
    next = u64Max :=
  hk.2 rfl

/-- **Bridge to `I_A1`'s first conjunct.** Hypothesis `hstep`: at every
    step the audit log is the abstraction of a sequence-keyed store below
    the maximum, and the next step's is either the same store or the store
    after one write at the kernel's next sequence. -/
theorem bridge_I_A1_append_only (E : Exec)
    (hstep : ∀ t, ∃ s : SeqStore, (E.sys t).audit = s.abs ∧ s.tip < u64Max ∧
      ((E.sys (t + 1)).audit = s.abs ∨
        ∃ next r, SatisfiesIA1NextSeq s.tip next ∧ (E.sys (t + 1)).audit = (s.write next r).abs)) :
    ∀ t, Kept E.cfg.nodeOf (E.sys (t + 1)).horizon (E.sys t).audit (E.sys (t + 1)).audit := by
  intro t
  refine kept_of_prefix ?_
  obtain ⟨s, hs, hlt, hnext⟩ := hstep t
  rcases hnext with h | ⟨next, r, hk, h⟩
  · rw [hs, h]
    exact List.prefix_refl _
  · rw [hs, h, write_at_next_appends s next r hk hlt]
    exact List.prefix_append _ _

/-! ## `I-A2`: the export the kernel decides is complete -/

/-- **Bridge to `I_A2`.** `enc` maps a tenant to the kernel's `(hi, lo)`
    pair. Hypotheses:
    - `hX`: the export is the filter by a decision `inc` that meets the
      kernel's predicate, with `hasTenant = true` for every record. The
      model gives every record a tenant; production's tenantless system
      events are outside this map. -/
theorem bridge_I_A2 (E : Exec) (enc : TenantId → Nat × Nat)
    (henc : ∀ a b, enc a = enc b → a = b)
    (inc : Record → TenantId → Bool)
    (hk : ∀ r ten, SatisfiesIA2Export true (enc r.tenant).1 (enc r.tenant).2
      (enc ten).1 (enc ten).2 (inc r ten))
    (hX : ∀ ten recs, E.cfg.tenantExport ten recs = recs.filter (fun r => inc r ten)) :
    I_A2 E := by
  refine ⟨fun ten recs r hr ht => ?_, fun ten recs r hr => ?_⟩
  · rw [hX, List.mem_filter]
    refine ⟨hr, ?_⟩
    subst ht
    exact (hk r r.tenant).2.mpr ⟨rfl, rfl, rfl⟩
  · rw [hX, List.mem_filter] at hr
    obtain ⟨_, hhi, hlo⟩ := (hk r ten).2.mp hr.2
    exact henc _ _ (Prod.ext hhi hlo)

/-- The converse, which `I_A2` does not state: with an injective encoding,
    the export holds no other tenant's record. -/
theorem export_no_cross_tenant (E : Exec) (enc : TenantId → Nat × Nat)
    (henc : ∀ a b, enc a = enc b → a = b)
    (inc : Record → TenantId → Bool)
    (hk : ∀ r ten, SatisfiesIA2Export true (enc r.tenant).1 (enc r.tenant).2
      (enc ten).1 (enc ten).2 (inc r ten))
    (hX : ∀ ten recs, E.cfg.tenantExport ten recs = recs.filter (fun r => inc r ten)) :
    ∀ ten recs r, r ∈ E.cfg.tenantExport ten recs → r.tenant = ten := by
  intro ten recs r hr
  rw [hX, List.mem_filter] at hr
  obtain ⟨_, hhi, hlo⟩ := (hk r ten).2.mp hr.2
  exact henc _ _ (Prod.ext hhi hlo)

/-! ## Non-vacuity -/

/-- A write at the kernel's next sequence on an empty store yields a
    one-record log. -/
theorem witness_first_write (r : Record) :
    (SeqStore.write { entry := fun _ => r, tip := 0 } 1 r).abs = [r] := by
  simp [SeqStore.write, SeqStore.abs, List.range_succ]

end Kiseki.Theorem.BridgeAuditPolicyKernel
