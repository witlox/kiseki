# ADR-057 §2b.3: five of six emission claims have no enforcement point

**Date**: 2026-12-13
**Raised by**: implementer, executing ADR-057 §2b.3 as the first
implementation task
**Severity**: HIGH — §1's "Emission point" column is mostly aspirational,
and two of the gaps are compliance-relevant
**Status** (2027-01-02): **closed.** ADR-057 is at rev 4.
`verification/absent-producers.py` holds the event classes that nothing produces.

**Earlier status**: open — ADR-057 §1 needs a rev 3; no descriptor should be
wired until it has one

---

## Why this pass exists

ADR-057 §2b.3 states the rule: *"the operations themselves must have
production callers."* Emission is specified as a side effect of an
enforcement point (§2), so an emission claim is unimplementable when the
enforcement point does not exist. Writing the audit call anyway produces a
line of code that never executes — indistinguishable, in every report this
programme produces, from an enforced rule.

Before this pass, exactly one of the claims had been checked:
`enter_maintenance`, whose only caller anywhere is
`kiseki-log/tests/log_scenarios.rs:162`. This is the other six.

## Result

**One of six is live.**

| # | Claim (ADR-057 §1) | Enforcement point | Live? |
|---|---|---|---|
| 1 | device force-init over an existing superblock | storage admin path | **NO — the operation does not exist** |
| 2 | admin-triggered chunk repair | chunk repair entry | **YES** |
| 3 | blocked federation replication (data residency) | `kiseki-control` federation gate | **NO — no gate exists** |
| 4 | tenant configures a Vault provider | external-KMS config path | **NO — no production config path** |
| 5 | internal-provider crypto-shred | shred path | **NO — unreachable for the internal provider** |
| 6 | post-shred decrypt-cache wipe (R4) | shred-signal subscriber | **NO — no subscriber** |
| — | *(prior)* `enter_maintenance` | control-plane maintenance | **NO — test-only caller** |

### 1. Device force-init — the operation does not exist

Both device backends refuse unconditionally and take **no force
parameter**:

- `kiseki-block/src/file.rs:54` — `pub fn init(path: &Path, size_bytes: u64)`.
  At `:58-65` it reads the first 4 KiB, and on `MAGIC` returns
  `BlockError::AlreadyInitialized`. There is no override argument.
- `kiseki-block/src/uring_file.rs:133` — `pub fn try_init(path, size_bytes)`,
  same guard at `:141`.
- `kiseki-block/src/raw.rs:169-194` — detects an existing superblock and
  **opens** it; the overwrite branch runs only when `MAGIC` is absent.

`BlockError::AlreadyInitialized`'s own doc says *"(use `--force` to
reinitialize)"* (`error.rs:33`). **No `--force` flag exists** anywhere in
the workspace — no `long = "force"`, no `force: bool` field, no `"--force"`
string.

So there is no operation to audit. The claim cannot be satisfied by
emitting anything; it requires building force-init first, at which point
the audit event ships with it.

*Incidental:* `BlockError::ExistingFilesystem` has **zero** references
outside its definition — a dead error variant.

### 2. Admin-triggered chunk repair — live, and cleanly so

`storage_admin.rs:1576` `async fn repair_chunk`, inside
`impl StorageAdminService for StorageAdminGrpc` (`:479`) — a tonic service
impl, which is a production root. It calls
`ScrubScheduler::repair_one_chunk` at `:1602` and already records
`RepairTrigger::Manual` (`:1593`), which is exactly the
admin-versus-scheduler distinction the audit event needs.

**This is the one claim that can be implemented as specified**, and the
trigger enum means the event can state *why* the repair happened without
new plumbing.

### 3. Federation residency — no gate, and the test asserts nothing

Three findings, compounding:

- **`FederationError::DataResidencyViolation`
  (`kiseki-control/src/federation.rs:74`) is never constructed.** Its only
  reference outside the definition is the `From` conversion at `:82` that
  maps it to `ControlError::Rejected`. Nothing produces it.
- **No residency predicate exists.** Searching `crates/` for
  `can_replicate`, `replication_allowed`, `residency_allowed` and
  `*_residency` returns matches only in
  `kiseki-acceptance/tests/steps/control.rs`. Every `pub fn` on
  `FederationRegistry` (`:95-194`) is peer-registry management —
  `register_peer`, `deregister_peer`, `mark_unreachable`, `active_count`,
  `is_connected`. There is no replication decision to block.
- **The `#[then]` step that claims to verify it asserts nothing:**

```rust
#[then(regex = r#"^data residency constraints from "([^"]*)" are enforced$"#)]
async fn then_data_residency(w: &mut KisekiWorld, _tag: String) {
    // Enforced by swiss-residency tag.
}
```

`crates/kiseki-acceptance/tests/steps/control.rs:989-992`. The body is one
comment. Its neighbour `then_audit_union` (`:994-997`) is the same —
*"// Union of audit requirements — implicit."*

**This is a gate gap, not just a bad test.** `self-witnessing-steps`
(added in #305) catches a `Then` that asserts state the step itself
wrote. An **empty** `Then` writes nothing, so it passes that gate while
asserting strictly less than a self-witnessing one. Recommend extending
the gate to flag any `#[then]` whose body contains no `assert`, `panic`,
`expect`, `unwrap` or `?` — with an allowlist for the deliberate
observe-only pattern at `operational.rs:2497-2512`.

`ReplicationBlocked` is the one new enum variant ADR-057 R1 left in scope.
It has nothing to attach to.

### 4. Tenant KMS configuration — implemented, unreachable

Four `TenantKmsProvider` implementations exist and are feature-gated in
`release.yml:170` (`kms-vault`, `kms-aws`, `kms-azure`, `kms-gcp`).

But the **only** registry that holds them is
`crates/kiseki-acceptance/tests/world/kms.rs:11` —
`pub providers: HashMap<String, Arc<dyn TenantKmsProvider>>` — which is
test-only. `VaultKmsProvider` is constructed exactly once in the
workspace, at `kiseki-acceptance/tests/steps/kms.rs:419`. Searching
`crates/*/src/` for a provider registry or a `set_provider` /
`configure_kms` entry point returns nothing, and `kiseki-server` contains
no reference to `vault` at all.

So ADR-028's external-KMS story is built at the provider layer and has no
configuration surface. **A tenant cannot select a KMS provider through the
product.** There is no "tenant configures a Vault provider" event because
there is no such operation.

### 5. Internal-provider crypto-shred — the endpoint is honest, the internal path is dead

`shred_tenant` (`kiseki-crypto/src/shred.rs:21`) has **zero production
callers** — all eleven references are in
`kiseki-acceptance/tests/steps/`. `check_shred_allowed` (`:56`) has
**zero references anywhere** outside its own file.

`api_keys_shred` (`admin_extra.rs:3152`) is **not** the
"returns 200 without shredding" defect it is sometimes described as. Read
in full, it is deliberate and self-documenting: it parses the tenant id,
emits `crypto_shred_force_override_event`, and returns a message stating
*"crypto-shred audit event recorded for tenant X; **tenant-side KMS
destruction is the authoritative step** (see
docs/admin/key-management.md)"*. For an **external**-KMS tenant that is
the correct division of labour.

The gap is that **it never branches on provider type.** Every tenant is
handled as external-KMS, so for an internal-provider tenant the response
directs the operator to a tenant-side KMS that, per finding 4, cannot even
be configured — and the authoritative internal step, `shred_tenant`, is
never called.

**Compliance consequence, and this is the sharpest item in the pass.** The
event emitted is named `crypto_shred_force_override_event` and is emitted
**unconditionally on every shred request**, while `check_shred_allowed` —
the function that would evaluate retention holds — is never called.
ADR-010 §4 specifies that override is the *exception*, requiring
`force_without_hold_check: true` plus an audit entry documenting the
reason. As built, every shred is recorded as a force-override and no hold
is ever checked, so **the audit log cannot distinguish a shred that
legitimately had no holds from one that bypassed a retention hold.** That
is the opposite of what ADR-010 §4 and I-C2b exist to provide.

### 6. Post-shred decrypt-cache wipe — no subscriber

Unchanged from
`2026-12-13-comments-that-claim-wiring-that-does-not-exist.md` §1.
`MemGateway::wipe_decrypt_cache` has zero references anywhere, and
`kiseki-server` has no crypto-shred signal handling — only the
`kiseki_crypto_shred_total` metric and the `kiseki-admin` CLI subcommand.
R4 decided this gets wired; it is not wired yet.

## What this means for ADR-057

§1's table reads as a work list against existing enforcement points. For
five of six rows there is no enforcement point, so the table is a list of
**features to build**, each with an audit event as a sub-task. That is a
materially different piece of work from "add emission at six places", and
the ADR should say which it is.

Nothing in ADR-057's Decision is wrong. §2 (emission as a side effect of
the enforcement point), §2b (descriptors and one consumer), §3 (sink not
optional), §4 (`KeyRotation` tenant attribution and central timestamp
stamping) and §5 (the alert seam) all stand, and §4 is implementable today
because its enforcement point — `MemKeyStore::rotate` — **is** live. The
defect is confined to §1's premise.

## What is asked

1. **ADR-057 rev 3: re-scope §1.** Mark each row with its enforcement
   point's status, and split the table into *emission to add* (claim 2,
   plus §4's `KeyRotation`) and *operation to build, audit included*
   (claims 1, 3, 4, 5, 6). Keep the rows — per R1's precedent, a claim
   closed by a finding should be recorded as closed, not deleted.
2. **Implement §4 and claim 2 now.** Both have live enforcement points,
   neither depends on anything in this file, and together they take the
   emitted-event count from 5 to 7 with real callers.
3. **Decide the crypto-shred compliance gap separately and first.** It is
   not an audit-emission question. Either `api_keys_shred` calls
   `check_shred_allowed` and refuses when a hold exists — emitting a
   force-override *only* when overridden — or ADR-010 §4 is amended to say
   holds are not checked server-side. The present state satisfies neither
   reading of ADR-010.
4. **Extend `self-witnessing-steps` to catch empty `Then` steps.** Two
   exist in `control.rs` alone; the gate's current rule cannot see them.
5. **Confirm whether claims 1 and 4 are wanted at all.** Device force-init
   and tenant-selectable KMS are both unbuilt features, not wiring gaps.
   If neither is planned, both claims should be closed against that
   decision rather than left looking unimplemented — the R1 pattern.

## Method, and its limit

For each claim: locate the operation, enumerate its references across
`crates/`, and classify each as production, test, or definition-only. A
claim counts as live only with a caller reachable from a production root —
`fn main`, a framework trait impl (tonic service, axum handler, `fuser::
Filesystem`, `openraft::RaftStorage`), or a `pub extern "C"` export.

**Limit**: this is reference analysis, not execution. A function with a
production caller on a branch that never runs would read as live here.
Claim 2 is the only positive result, and its caller is a tonic service
method, so the exposure is small — but it is not proof of execution. The
metrics-delta BDD template
(`multi_node.rs:1493-1533`) is what would prove it, and that belongs with
the implementation.
