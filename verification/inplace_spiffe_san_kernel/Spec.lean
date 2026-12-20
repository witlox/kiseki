/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/spiffe_san_kernel.rs` (9/9 bodies, `I-NG1`, `I-NG5`,
  `I-NG17`, `I-NG21`, `I-Auth1`, `I-Auth3`):
  1. `is_ascii_byte` (`I-NG1`): ASCII-only byte check (`b ≤ 127`) blocking IDN homographs.
  2. `is_ascii_lowercase_byte` (`I-NG1`): ASCII-only and no uppercase `A..=Z` (`65..=90`).
  3. `decode_hex_nibble` (`I-NG1`): exact hex nibble decoder (`0..=15` or `255`).
  4. `is_rfc3986_unreserved_byte` (`I-NG1`): RFC 3986 §2.3 unreserved character class.
  5. `decoded_percent_byte_admissible` (`I-NG1`): rejects invalid hex and percent-encoded unreserved bytes.
  6. `tenant_san_count_unique` (`I-NG21`): exact single-tenant SAN URI uniqueness (`count = 1`).
  7. `idempotency_key_len_valid` (`I-NG1`, `I-NG5`): `1..=64` byte idempotency-key boundary.
  8. `spiffe_domain_and_path_nonempty` (`I-Auth1`, `I-Auth3`): non-empty trust domain & path.
  9. `fabric_binding_admitted` (`I-Auth1`, D32a, D38b S3a): a fabric identity binds to a
     voter only when exactly one voter carries it, and never as an IP in production.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idIsAscii : String := "rust-path-v1::is_ascii_byte"
def idIsAsciiLower : String := "rust-path-v1::is_ascii_lowercase_byte"
def idHexNibble : String := "rust-path-v1::decode_hex_nibble"
def idUnreserved : String := "rust-path-v1::is_rfc3986_unreserved_byte"
def idPercentAdm : String := "rust-path-v1::decoded_percent_byte_admissible"
def idSanUnique : String := "rust-path-v1::tenant_san_count_unique"
def idIdempLen : String := "rust-path-v1::idempotency_key_len_valid"
def idSpiffeNonempty : String := "rust-path-v1::spiffe_domain_and_path_nonempty"
def idFabricBinding : String := "rust-path-v1::fabric_binding_admitted"

def SatisfiesING1Ascii (b : Nat) (ok : Bool) : Prop :=
  ok = true ↔ b ≤ 127

def SatisfiesING1AsciiLower (b : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (b ≤ 127 ∧ (b < 65 ∨ 90 < b))

def SatisfiesING1HexNibble (b out : Nat) : Prop :=
  (48 ≤ b ∧ b ≤ 57 → out = b - 48 ∧ out < 16) ∧
  (65 ≤ b ∧ b ≤ 70 → out = b - 55 ∧ out < 16) ∧
  (97 ≤ b ∧ b ≤ 102 → out = b - 87 ∧ out < 16) ∧
  (¬(48 ≤ b ∧ b ≤ 57) ∧ ¬(65 ≤ b ∧ b ≤ 70) ∧ ¬(97 ≤ b ∧ b ≤ 102) → out = 255)

def SatisfiesING1Unreserved (b : Nat) (unres : Bool) : Prop :=
  unres = true ↔
    ((65 ≤ b ∧ b ≤ 90) ∨ (97 ≤ b ∧ b ≤ 122) ∨ (48 ≤ b ∧ b ≤ 57) ∨
     b = 45 ∨ b = 46 ∨ b = 95 ∨ b = 126)

def SatisfiesING1PercentAdm (hi lo : Nat) (unres ok : Bool) : Prop :=
  ok = true ↔ (hi < 16 ∧ lo < 16 ∧ unres = false)

def SatisfiesING21SanUnique (cnt : Nat) (ok : Bool) : Prop :=
  (cnt = 0 → ok = false) ∧
  (2 ≤ cnt → ok = false) ∧
  (ok = true ↔ cnt = 1)

def SatisfiesING1IdempLen (len : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (1 ≤ len ∧ len ≤ 64)

def SatisfiesIAuth3Spiffe (domLen pathSegs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (0 < domLen ∧ 0 < pathSegs)

/-- D32a, D38b S3a: exactly one matching voter, and not an IP identity in a
    production cluster. -/
def SatisfiesIAuth1FabricBinding (matching : Nat) (isIp prod ok : Bool) : Prop :=
  ok = true ↔ (matching = 1 ∧ ¬ (isIp = true ∧ prod = true))

/-- Non-vacuity of the binding rule: a name binds in production, an IP binds
    outside it, an IP is refused in production, and zero or two matches refuse. -/
theorem fabric_binding_nonvacuous :
    SatisfiesIAuth1FabricBinding 1 false true true ∧
    SatisfiesIAuth1FabricBinding 1 true false true ∧
    SatisfiesIAuth1FabricBinding 1 true true false ∧
    SatisfiesIAuth1FabricBinding 0 false false false ∧
    SatisfiesIAuth1FabricBinding 2 false false false := by
  dsimp only [SatisfiesIAuth1FabricBinding]
  refine ⟨by decide, by decide, by decide, by decide, by decide⟩

/-- Non-vacuity witnesses across all 8 SPIFFE & SAN canonicalization invariants,
    including `%2D` (`'-' = 45` rejected) and `%2F` (`'/' = 47` permitted). -/
theorem spiffe_san_kernel_nonvacuous :
    SatisfiesING1Ascii 107 true ∧
    SatisfiesING1Ascii 208 false ∧
    SatisfiesING1AsciiLower 107 true ∧
    SatisfiesING1AsciiLower 75 false ∧
    SatisfiesING1HexNibble 50 2 ∧
    SatisfiesING1HexNibble 68 13 ∧
    SatisfiesING1HexNibble 70 15 ∧
    SatisfiesING1HexNibble 90 255 ∧
    SatisfiesING1Unreserved 45 true ∧
    SatisfiesING1Unreserved 47 false ∧
    SatisfiesING1PercentAdm 2 13 true false ∧
    SatisfiesING1PercentAdm 2 15 false true ∧
    SatisfiesING21SanUnique 1 true ∧
    SatisfiesING21SanUnique 0 false ∧
    SatisfiesING21SanUnique 2 false ∧
    SatisfiesING1IdempLen 16 true ∧
    SatisfiesING1IdempLen 65 false ∧
    SatisfiesIAuth3Spiffe 6 2 true := by
  dsimp only [SatisfiesING1Ascii, SatisfiesING1AsciiLower, SatisfiesING1HexNibble,
    SatisfiesING1Unreserved, SatisfiesING1PercentAdm, SatisfiesING21SanUnique,
    SatisfiesING1IdempLen, SatisfiesIAuth3Spiffe]
  refine ⟨by decide, by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide, by decide⟩

noncomputable def IsAsciiContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIsAscii ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING1Ascii sB.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def IsAsciiLowerContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIsAsciiLower ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING1AsciiLower sB.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def HexNibbleContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idHexNibble ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesING1HexNibble sB.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def UnreservedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idUnreserved ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ unres : Bool,
          SatisfiesING1Unreserved sB.bits.toNat unres ∧
          Behavior ep q (.returned ⟨.bool unres, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool unres, ⟨[]⟩⟩)
      | _ => False

noncomputable def PercentAdmContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPercentAdm ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sHi, .scalar sLo, .bool unres] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING1PercentAdm sHi.bits.toNat sLo.bits.toNat unres ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def SanUniqueContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSanUnique ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCnt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING21SanUnique sCnt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def IdempLenContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIdempLen ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sLen] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING1IdempLen sLen.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def SpiffeNonemptyContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSpiffeNonempty ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sDom, .scalar sPath] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIAuth3Spiffe sDom.bits.toNat sPath.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def FabricBindingContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFabricBinding ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sM, .bool isIp, .bool prod] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIAuth1FabricBinding sM.bits.toNat isIp prod ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  IsAsciiContract p ∧
  IsAsciiLowerContract p ∧
  HexNibbleContract p ∧
  UnreservedContract p ∧
  PercentAdmContract p ∧
  SanUniqueContract p ∧
  IdempLenContract p ∧
  SpiffeNonemptyContract p ∧
  FabricBindingContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
