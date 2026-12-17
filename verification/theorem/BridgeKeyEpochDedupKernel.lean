/-
  Phase 25: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_key_epoch_dedup_kernel` (`crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs`).

  - `I-K10`: **bridged, conditional** (`bridge_I_K10`). `derive_chunk_id`
    (`crates/kiseki-crypto/src/chunk_id.rs`) refuses an inadmissible mode,
    then takes the ID form from `chunk_id_keyed(policy_code)`: keyed
    exactly for `TenantIsolated (1)`. If every chunk ID in every artifact
    has the form that kernel chose, for a policy code that is `1` exactly
    when the model's dedup flag `S.keyed` is set for the chunk's owner,
    then every artifact meets `IdsOk`.

  The bridge uses the kernel's equivalence in both directions: a global
  hash comes only from a non-keyed code, a keyed ID only from code `1`.
  Replace the predicate by `True` and the proof fails.

  The hypothesis states how production calls the kernel. Two facts sit
  outside it and are recorded in the obligation row: the policy is set per
  gateway, not per tenant (`crates/kiseki-gateway/src/mem_gateway.rs`), so
  `S.keyed` is the same for every tenant a gateway serves; and the shipped
  server sets `TenantIsolated` (`crates/kiseki-server/src/runtime.rs`).

  The predicate is restated byte-identical under a `kernel-bridge-sync`
  marker.
-/
import TheoremNLemmas

namespace Kiseki.Theorem.BridgeKeyEpochDedupKernel

open Kiseki.Theorem

/-! ## The kernel's predicate (copied from `inplace_key_epoch_dedup_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_key_epoch_dedup_kernel SatisfiesIK10ChunkIdKeyed
def SatisfiesIK10ChunkIdKeyed (policyCode : Nat) (keyed : Bool) : Prop :=
  keyed = true ↔ policyCode = 1

/-! ## How production produces a chunk ID -/

/-- A chunk ID as `derive_chunk_id` produces it: the form (`isMac`) is the
    kernel's output for a policy code that is `1` exactly when the owner is
    on keyed IDs. -/
def KernelId (S : SecExec) (r : PRef) (isMac : Bool) : Prop :=
  r.kind = .chunk ∧ ∃ code keyed, SatisfiesIK10ChunkIdKeyed code keyed ∧
    (code = 1 ↔ S.keyed r.owner = true) ∧ keyed = isMac

/-- Every chunk ID inside a term was produced by the kernel's choice. -/
def IdsFromKernel (S : SecExec) : Term → Prop
  | .hashId r => KernelId S r false
  | .macId r => KernelId S r true
  | .seal _ _ m => IdsFromKernel S m
  | .pair a b => IdsFromKernel S a ∧ IdsFromKernel S b
  | _ => True

theorem kernel_ids_ok (S : SecExec) : ∀ m, IdsFromKernel S m → IdsOk S m
  | .hdr _, _ => trivial
  | .pt _, _ => trivial
  | .keyMat _, _ => trivial
  | .hashId r, ⟨hk, code, keyed, hsat, hcode, hf⟩ => by
    refine ⟨hk, ?_⟩
    cases hown : S.keyed r.owner with
    | false => rfl
    | true =>
      have h1 : code = 1 := hcode.mpr hown
      have : keyed = true := hsat.mpr h1
      rw [hf] at this
      cases this
  | .macId r, ⟨hk, code, keyed, hsat, hcode, hf⟩ => by
    refine ⟨hk, ?_⟩
    subst hf
    exact hcode.mp (hsat.mp rfl)
  | .seal _ _ m, h => kernel_ids_ok S m h
  | .pair a b, ⟨ha, hb⟩ => ⟨kernel_ids_ok S a ha, kernel_ids_ok S b hb⟩

/-- **I-K10** for an execution whose chunk IDs all take the form the kernel
    chose. -/
theorem bridge_I_K10 (S : SecExec)
    (hgen : ∀ τ P, ∀ a ∈ S.arts τ P, IdsFromKernel S a.2) : I_K10 S :=
  fun τ P a ha => kernel_ids_ok S a.2 (hgen τ P a ha)

end Kiseki.Theorem.BridgeKeyEpochDedupKernel
