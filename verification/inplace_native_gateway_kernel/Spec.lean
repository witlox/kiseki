/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-proto/src/native_gateway_kernel.rs` (11/11 bodies, `I-NG6c`,
  `I-NG9`, `I-NG11`, `I-NG12`, `I-NG14`, `I-NG18`, `I-NG19`, `I-NG22`, `I-NG24`,
  `I-NG26`, `I-NG28`):
  1. `trusted_compute_config_admissible` (`I-NG6c`): dual-flag `TrustedCompute => best_effort`.
  2. `classify_write_rpc_mode` (`I-NG9`): unary / streaming / 64 MiB multipart tiering.
  3. `stream_open_admitted` (`I-NG11`): pre-allocation concurrent stream cap.
  4. `fenced_write_check_order` (`I-NG12`, `I-NG18`): fencing validated strictly BEFORE dedup.
  5. `lease_acquire_on_node_allowed` (`I-NG14`): drain-quiesce lease TTL check.
  6. `workflow_ref_write_policy_outcome` (`I-NG19`): `workflow_ref` required vs `unattributed`.
  7. `stream_frame_transition` (`I-NG24`): single-`first`-frame stream automaton.
  8. `next_monotonic_inode` (`I-NG22`): never-reused monotonic 64-bit inode allocator.
  9. `node_bindings_state_consistent` (`I-NG28`): `NodeBindings` drain-state consistency table.
  10. `cxi_pre_decode_dos_admitted` (`I-NG26`): CXI 4-gate pre-decode DoS limiter.
  11. `inode_successor_exists` (`I-NG22`): the allocator's guard — a counter at
      `last` has a successor iff `last < u64Max` (Phase 19a).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def u64Max : Nat := 18446744073709551615

def idTrustedComp : String := "rust-path-v1::trusted_compute_config_admissible"
def idWriteMode : String := "rust-path-v1::classify_write_rpc_mode"
def idStreamCap : String := "rust-path-v1::stream_open_admitted"
def idFencedOrder : String := "rust-path-v1::fenced_write_check_order"
def idDrainLease : String := "rust-path-v1::lease_acquire_on_node_allowed"
def idWfPolicy : String := "rust-path-v1::workflow_ref_write_policy_outcome"
def idStreamAuto : String := "rust-path-v1::stream_frame_transition"
def idNextInode : String := "rust-path-v1::next_monotonic_inode"
def idNodeBind : String := "rust-path-v1::node_bindings_state_consistent"
def idCxiDos : String := "rust-path-v1::cxi_pre_decode_dos_admitted"
def idSuccExists : String := "rust-path-v1::inode_successor_exists"

def SatisfiesING6cTrusted (isTC isBest ok : Bool) : Prop :=
  (isTC = true ∧ isBest = false → ok = false) ∧
  (ok = true ↔ (isTC = false ∨ isBest = true))

def SatisfiesING9WriteMode (payload inlineThr out : Nat) : Prop :=
  out ≤ 2 ∧
  (payload ≤ inlineThr → out = 0) ∧
  (inlineThr < payload ∧ payload ≤ 67108864 → out = 1) ∧
  (67108864 < payload ∧ inlineThr < payload → out = 2)

def SatisfiesING11StreamCap (active cap : Nat) (ok : Bool) : Prop :=
  ok = true ↔ active < cap

def SatisfiesING18FencedOrder
    (hasLease : Bool) (curr pres : Nat) (inDedup : Bool) (out : Nat) : Prop :=
  let tokenOk : Prop := pres = 0 ∨ (hasLease = true ∧ pres = curr)
  out ≤ 2 ∧
  (¬tokenOk → out = 2) ∧
  (tokenOk ∧ inDedup = true → out = 1) ∧
  (tokenOk ∧ inDedup = false → out = 0)

def SatisfiesING14DrainLease
    (draining : Bool) (ttl quiesce : Nat) (ok : Bool) : Prop :=
  (draining = false → ok = true) ∧
  (draining = true → (ok = true ↔ (0 < quiesce ∧ ttl ≤ quiesce)))

def SatisfiesING19WfPolicy (present req : Bool) (out : Nat) : Prop :=
  out ≤ 2 ∧
  (present = true → out = 0) ∧
  (present = false ∧ req = true → out = 2) ∧
  (present = false ∧ req = false → out = 1)

def SatisfiesING24StreamAuto (state frame next : Nat) : Prop :=
  next ≤ 3 ∧
  (state = 0 ∧ frame = 0 → next = 1) ∧
  (state = 0 ∧ frame ≠ 0 → next = 3) ∧
  (state = 1 ∧ frame = 0 → next = 3) ∧
  (state = 1 ∧ frame = 1 → next = 1) ∧
  (state = 1 ∧ frame = 2 → next = 2) ∧
  (2 ≤ state → next = 3)

def SatisfiesING22NextInode (last next : Nat) : Prop :=
  (last < u64Max → next = last + 1 ∧ last < next) ∧
  (last = u64Max → next = 0)

/-- `I-NG22` guard: the counter at `last` has a successor iff `last < u64Max`. -/
def SatisfiesING22SuccessorExists (last : Nat) (ok : Bool) : Prop :=
  ok = true ↔ last < u64Max

/-- `I-NG22`: a counter step admitted by the guard never takes the wrap
branch: the new counter value is `last + 1`, strictly above `last`. This
composes two predicates; it does not by itself prove the caller's
inode table holds no key at or above the counter. -/
theorem successor_guard_excludes_wrap {last next : Nat}
    (hG : SatisfiesING22SuccessorExists last true)
    (hN : SatisfiesING22NextInode last next) : next = last + 1 ∧ last < next :=
  hN.1 (hG.mp rfl)

def SatisfiesING28NodeBind
    (stateC : Nat) (empty allDrain noneDrain ok : Bool) : Prop :=
  ok = true ↔
    (((stateC = 3 ∨ stateC = 4) ∧ empty = true) ∨
     (stateC = 2 ∧ empty = false ∧ allDrain = true) ∨
     ((stateC = 0 ∨ stateC = 1) ∧ empty = false ∧ noneDrain = true))

def SatisfiesING26CxiDos
    (rate maxRate total cert sig : Nat) (cooldown : Bool)
    (qDepth qCap : Nat) (ok : Bool) : Prop :=
  (cooldown = true → ok = false) ∧
  (ok = true ↔
    (cooldown = false ∧ rate < maxRate ∧ total ≤ 16384 ∧
     cert ≤ 8192 ∧ sig ≤ 128 ∧ qDepth < qCap))

/-- Fencing-before-dedup dominance (`I-NG18`): a stale fencing token returns
    `2 = RejectLeaseFenced` even when `inDedup = true`. A token is never 0. -/
theorem stale_fencing_blocks_dedup_replay
    {hasLease : Bool} {curr pres out : Nat}
    (hNe : hasLease = false ∨ pres ≠ curr) (hTok : pres ≠ 0)
    (h : SatisfiesING18FencedOrder hasLease curr pres true out) :
    out = 2 := by
  apply h.2.1
  intro hOk
  cases hOk with
  | inl h0 => exact hTok h0
  | inr h1 =>
    cases hNe with
    | inl hF => rw [hF] at h1; cases h1.1
    | inr hN => exact hN h1.2

/-- A write that names no lease is not fenced, whoever holds one (ADR-042 §9.1). -/
theorem unleased_write_is_not_fenced
    {hasLease inDedup : Bool} {curr out : Nat}
    (h : SatisfiesING18FencedOrder hasLease curr 0 inDedup out) :
    out ≠ 2 := by
  cases inDedup with
  | true => rw [h.2.2.1 ⟨Or.inl rfl, rfl⟩]; decide
  | false => rw [h.2.2.2 ⟨Or.inl rfl, rfl⟩]; decide

/-- Non-vacuity witnesses across all 11 native-gateway & CXI bodies, including the
`cap = 0` and `last = u64Max` boundaries (Phase 19a, 19e (a)/(b)). -/
theorem native_gateway_kernel_nonvacuous :
    SatisfiesING6cTrusted true true true ∧
    SatisfiesING6cTrusted true false false ∧
    SatisfiesING9WriteMode 4096 8192 0 ∧
    SatisfiesING9WriteMode 16384 8192 1 ∧
    SatisfiesING9WriteMode 70000000 8192 2 ∧
    SatisfiesING11StreamCap 255 256 true ∧
    SatisfiesING11StreamCap 0 0 false ∧
    SatisfiesING18FencedOrder true 5 4 true 2 ∧
    SatisfiesING18FencedOrder true 5 5 true 1 ∧
    SatisfiesING18FencedOrder true 5 0 false 0 ∧
    SatisfiesING18FencedOrder false 5 5 false 2 ∧
    SatisfiesING14DrainLease true 10000 30000 true ∧
    SatisfiesING14DrainLease true 40000 30000 false ∧
    SatisfiesING19WfPolicy false true 2 ∧
    SatisfiesING19WfPolicy false false 1 ∧
    SatisfiesING24StreamAuto 0 0 1 ∧
    SatisfiesING24StreamAuto 1 0 3 ∧
    SatisfiesING24StreamAuto 0 1 3 ∧
    SatisfiesING22NextInode 100 101 ∧
    SatisfiesING22NextInode u64Max 0 ∧
    SatisfiesING22SuccessorExists 100 true ∧
    SatisfiesING22SuccessorExists (u64Max - 1) true ∧
    SatisfiesING22SuccessorExists u64Max false ∧
    SatisfiesING28NodeBind 2 false true false true ∧
    SatisfiesING28NodeBind 3 true false true true ∧
    SatisfiesING26CxiDos 10 100 4096 2048 72 false 4 64 true ∧
    SatisfiesING26CxiDos 10 100 20000 2048 72 false 4 64 false := by
  dsimp only [SatisfiesING6cTrusted, SatisfiesING9WriteMode, SatisfiesING11StreamCap,
    SatisfiesING18FencedOrder, SatisfiesING14DrainLease, SatisfiesING19WfPolicy,
    SatisfiesING24StreamAuto, SatisfiesING22NextInode, SatisfiesING22SuccessorExists,
    SatisfiesING28NodeBind,
    SatisfiesING26CxiDos, u64Max]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide⟩

noncomputable def TrustedCompContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idTrustedComp ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool tc, .bool best] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING6cTrusted tc best ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def WriteModeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idWriteMode ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPay, .scalar sThr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesING9WriteMode sPay.bits.toNat sThr.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def StreamCapContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idStreamCap ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sAct, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING11StreamCap sAct.bits.toNat sCap.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def FencedOrderContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFencedOrder ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hasH, .scalar sCurr, .scalar sPres, .bool inDed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesING18FencedOrder hasH sCurr.bits.toNat sPres.bits.toNat inDed sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def DrainLeaseContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDrainLease ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool dr, .scalar sTtl, .scalar sQ] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING14DrainLease dr sTtl.bits.toNat sQ.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def WfPolicyContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idWfPolicy ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool pres, .bool req] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesING19WfPolicy pres req sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def StreamAutoContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idStreamAuto ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSt, .scalar sFr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesING24StreamAuto sSt.bits.toNat sFr.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def NextInodeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextInode ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sLast] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesING22NextInode sLast.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def NodeBindContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNodeBind ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSt, .bool emp, .bool allD, .bool noneD] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING28NodeBind sSt.bits.toNat emp allD noneD ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CxiDosContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCxiDos ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sR, .scalar sMR, .scalar sTot, .scalar sCert, .scalar sSig,
         .bool cool, .scalar sQD, .scalar sQC] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING26CxiDos
            sR.bits.toNat sMR.bits.toNat sTot.bits.toNat sCert.bits.toNat sSig.bits.toNat
            cool sQD.bits.toNat sQC.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def SuccExistsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSuccExists ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sLast] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesING22SuccessorExists sLast.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  TrustedCompContract p ∧
  WriteModeContract p ∧
  StreamCapContract p ∧
  FencedOrderContract p ∧
  DrainLeaseContract p ∧
  WfPolicyContract p ∧
  StreamAutoContract p ∧
  NextInodeContract p ∧
  NodeBindContract p ∧
  CxiDosContract p ∧
  SuccExistsContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
