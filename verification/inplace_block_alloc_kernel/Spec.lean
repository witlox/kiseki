/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-block/src/block_alloc_kernel.rs` (6/6 bodies, `ADR-029`, `I-C7`, `I-C8`):
  1. `is_power_of_two_u32(n)` ↔ `0 < n ∧ Nat.land n (n - 1) = 0`.
  2. `extent_is_pow2_block_aligned(off, len, bs)` (`I-C7`):
     aligned iff `bs` is a positive power of two and both `off` and `len` have zero low mask bits.
  3. `free_range_in_bounds(blockOff, blockCount, totalBlocks)` (`I-C8`):
     overflow-immune `blockOff + blockCount ≤ totalBlocks` over unbounded `Nat`.
  4. `alloc_split_remainder_len(freeLen, needed)` (`I-C8`):
     exact block conservation `needed + rem = freeLen` whenever `needed ≤ freeLen`.
  5. `used_blocks_from_free(total, free)` (`I-C8`):
     exact space conservation `used + free = total` whenever `free ≤ total`.
  6. `superblock_headers_valid(...)` (`ADR-029`, `I-C8`):
     exact format version, positive power-of-two `block_size`, strictly ordered non-overlapping
     `[superblock_size ≤ bitmap_offset < bitmap_mirror_offset < data_offset)`, and `0 < total_blocks`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Init.Data.Nat.Bitwise.Basic
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idIsPow2 : String := "rust-path-v1::is_power_of_two_u32"
def idPow2Aligned : String := "rust-path-v1::extent_is_pow2_block_aligned"
def idFreeInBounds : String := "rust-path-v1::free_range_in_bounds"
def idSplitRem : String := "rust-path-v1::alloc_split_remainder_len"
def idUsedFromFree : String := "rust-path-v1::used_blocks_from_free"
def idSuperblockValid : String := "rust-path-v1::superblock_headers_valid"

def SatisfiesPow2 (n : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (0 < n ∧ Nat.land n (n - 1) = 0)

def SatisfiesIC7Aligned (off len bs : Nat) (aligned : Bool) : Prop :=
  aligned = true ↔
    (0 < bs ∧
     Nat.land bs (bs - 1) = 0 ∧
     Nat.land off (bs - 1) = 0 ∧
     Nat.land len (bs - 1) = 0)

def SatisfiesFreeInBounds (blockOff blockCount totalBlocks : Nat) (ok : Bool) : Prop :=
  ok = true ↔ blockOff + blockCount ≤ totalBlocks

def SatisfiesAllocSplit (freeLen needed rem : Nat) : Prop :=
  (needed ≤ freeLen → needed + rem = freeLen) ∧
  (freeLen ≤ needed → rem = 0)

def SatisfiesUsedConservation (total free used : Nat) : Prop :=
  (free ≤ total → used + free = total) ∧
  (total < free → used = 0)

def SatisfiesSuperblockValid
    (ver fmtVer bs total sbSize bmOff mirrorOff dataOff : Nat)
    (valid : Bool) : Prop :=
  valid = true ↔
    (ver = fmtVer ∧
     0 < bs ∧
     Nat.land bs (bs - 1) = 0 ∧
     sbSize ≤ bmOff ∧
     bmOff < mirrorOff ∧
     mirrorOff < dataOff ∧
     0 < total)

/-- Constructive non-vacuity witnesses for 4 KiB devices, overflow edges, and superblock layout. -/
theorem block_alloc_kernel_nonvacuous :
    SatisfiesPow2 4096 true ∧
    SatisfiesPow2 0 false ∧
    SatisfiesPow2 4097 false ∧
    SatisfiesIC7Aligned 8192 4096 4096 true ∧
    SatisfiesIC7Aligned 8193 4096 4096 false ∧
    SatisfiesFreeInBounds 18446744073709551615 1 1024 false ∧
    SatisfiesAllocSplit 100 4 96 ∧
    SatisfiesUsedConservation 1024 1023 1 ∧
    SatisfiesSuperblockValid 1 1 4096 262138 4096 4096 8192 12288 true := by
  dsimp only [SatisfiesPow2, SatisfiesIC7Aligned, SatisfiesFreeInBounds,
    SatisfiesAllocSplit, SatisfiesUsedConservation, SatisfiesSuperblockValid]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨fun _ => ⟨by decide, by decide⟩, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h.1 (by decide)⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h.2 (by decide)⟩
  · exact ⟨fun _ => ⟨by decide, by decide, by decide, by decide⟩, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h.2.2.1 (by decide)⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h (by decide)⟩
  · exact ⟨fun _ => by decide, fun h => absurd h (by decide)⟩
  · exact ⟨fun _ => by decide, fun h => absurd h (by decide)⟩
  · exact ⟨fun _ => ⟨rfl, by decide, by decide, by decide, by decide, by decide, by decide⟩,
           fun _ => rfl⟩

noncomputable def IsPow2Contract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIsPow2 ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sN] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesPow2 sN.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def Pow2AlignedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPow2Aligned ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOff, .scalar sLen, .scalar sBs] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ aligned : Bool,
          SatisfiesIC7Aligned sOff.bits.toNat sLen.bits.toNat sBs.bits.toNat aligned ∧
          Behavior ep q (.returned ⟨.bool aligned, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool aligned, ⟨[]⟩⟩)
      | _ => False

noncomputable def FreeInBoundsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFreeInBounds ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOff, .scalar sCnt, .scalar sTot] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesFreeInBounds sOff.bits.toNat sCnt.bits.toNat sTot.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def AllocSplitContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSplitRem ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFree, .scalar sNeed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sRem : ScalarVal,
          sRem.width = .i64 ∧ sRem.signed = false ∧ sRem.wf = true ∧
          SatisfiesAllocSplit sFree.bits.toNat sNeed.bits.toNat sRem.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sRem, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sRem, ⟨[]⟩⟩)
      | _ => False

noncomputable def UsedFromFreeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idUsedFromFree ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sTot, .scalar sFree] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sUsed : ScalarVal,
          sUsed.width = .i64 ∧ sUsed.signed = false ∧ sUsed.wf = true ∧
          SatisfiesUsedConservation sTot.bits.toNat sFree.bits.toNat sUsed.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sUsed, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sUsed, ⟨[]⟩⟩)
      | _ => False

noncomputable def SuperblockValidContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSuperblockValid ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sVer, .scalar sFmt, .scalar sBs, .scalar sTot,
         .scalar sSbSz, .scalar sBmOff, .scalar sMirOff, .scalar sDataOff] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ valid : Bool,
          SatisfiesSuperblockValid
            sVer.bits.toNat sFmt.bits.toNat sBs.bits.toNat sTot.bits.toNat
            sSbSz.bits.toNat sBmOff.bits.toNat sMirOff.bits.toNat sDataOff.bits.toNat
            valid ∧
          Behavior ep q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  IsPow2Contract p ∧
  Pow2AlignedContract p ∧
  FreeInBoundsContract p ∧
  AllocSplitContract p ∧
  UsedFromFreeContract p ∧
  SuperblockValidContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
