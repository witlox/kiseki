# ADR-003's tenant KEK wraps no secret, so crypto-shred cannot hold

**Status** (2026-12-15): **open**. The spec and the theorem are correct
and unchanged. ADR-003 is the wrong layer, and ADR-002 is ambiguous.

**Date:** 2026-12-15
**From:** Phase 23c of the theorem mechanization. The review of the
`KeyEnvelopeSeparation` bridge raised it.
**To:** architect (ADR-002, ADR-003), then implementer
**Severity:** security. It contradicts three Confirmed invariants:
- `I-K3`: payloads are encrypted with a system DEK "wrapped with tenant
  KEK";
- `I-K4`: the system cannot read plaintext "without tenant key material";
- `I-K5`: crypto-shred "renders previously-accessible data unreadable".

It also contradicts both lines of (N) in `specs/theorem.md` §4.

## The conflict

`003-system-dek-derivation.md` derives every chunk DEK as
`HKDF-SHA256(system_master_key[epoch], salt = chunk_id)`, locally on the
storage node. Each `kiseki-server` caches the master key. Its last
consequence says:

> Tenant KEK wraps the HKDF derivation parameters (epoch + chunk_id),
> not the DEK itself — unwrapping + HKDF derives the DEK

Neither parameter is secret: the epoch is a counter, and the chunk ID is
on every envelope header. Any holder of the master key can therefore
derive any chunk's DEK **without** the tenant KEK:
- every storage node;
- the key server;
- an insider who reads a node's memory (ADV-ARCH-04 accepts that risk).

So:
- **`I-K4` fails.** The system reads plaintext without tenant key
  material.
- **`I-K5` and (N)'s shred line fail.** Destroying `K_t` removes no
  input the derivation needs, so after the shred, Kiseki can still
  decrypt everything.
- **(N) line 1 fails for Kiseki processes**, which D10 lists among the
  principals. They hold no `K_t` and still read every tenant's data.
- **`I-K3` fails.** The tenant KEK does not wrap the DEK.

ADR-002 says "Tenant KEK wraps access to system DEK derivation
material". That is compatible with the spec only if the derivation
material includes a secret the tenant KEK protects. ADR-003 resolved the
question the other way.

## Precedence

Specs are ground truth (`.claude/CLAUDE.md` rule 3). The invariants are
Confirmed, and the theorem's (N) agrees with them. No Confirmed invariant
states ADR-003's derivation. `I-K19` even assumes that an operator needs
**both** the tenant-KEK group and the master-key group for full access,
which is the two-layer property ADR-003 removes. This is therefore not a
conflict between Confirmed invariants, and nothing in the spec changes.

## What the mechanization assumes

`verification/theorem/TheoremCrypto.lean` gives a data key the domain of
its tenant (`KeyName.dek t i`). `I_T3` says a principal holding any key
of `t`'s domain holds `t`'s authority. `I_K4` says such keys travel only
wrapped by `t`'s keys.

Under ADR-003 a storage node holds key material that yields
`dek t i` for every `t`. So the lemmas fail for the shipped design, and
`kiseki_safety` says nothing about it. The same holds for the hypothesis
`KeyOfOwner` in `BridgeKeyEnvelopeSeparation.lean`.

## For the architect

The decision is the architect's. Any fix must keep ADR-003's two
motivations: no per-chunk key storage, and no per-chunk key-manager RPC
(ADV-ARCH-01). Two directions keep both:
- make a tenant-held secret an input to the derivation; or
- wrap the derived DEK itself under the tenant KEK, as `I-K3` reads.

With cross-tenant dedup, both directions must also say what shredding one
tenant does to a chunk another tenant still references. D12 (b) already
declassifies that chunk's content for default-dedup tenants.

**Not checked.** The code was not read for this escalation (Phase 23 does
not touch `crates/`). `specs/findings/phase1-gate2.md:117` records that
`unwrap_tenant` extracts `(epoch, chunk_id)` from the tenant-wrapped
material, so the build most likely follows ADR-003.
