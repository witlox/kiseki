# ADR-003's tenant KEK wraps no secret, so crypto-shred cannot hold

**Status** (2026-12-26): **resolved.** The implementer layer is built too:
#332 was closed on 2026-12-17, and `I-K4` has its evidence in
`enforcement-map.md`.
- **Architect (done):**
  - ADR-003 Rev 2: a tenant-protected object secret in a two-stage
    derivation;
  - ADR-044 rev 3: the tenant root;
  - ADR-002 clarified;
  - ADR-007, ADR-028, ADR-040, ADR-042 and ADR-044 made consistent.
- **Analyst (done):** G37 in `theorem.md` §7. I-K3, I-K10, I-K17,
  I-K20, I-X2, I-T1, D7, D12 (b)/(c), A-K3, A-K4, the glossary, the
  domain model and F-K4 now agree with ADR-003 Rev 2.
- **Lean (done):**
  - Knowledge is now closed under key derivation, and `I_K4` gains a
    derivation half.
  - The reference model uses Rev 2's derivation.
  - `rev1_breaks_N` proves that Rev 1's derivation falsifies (N).
  - Both key bridges assume the derivation half, because neither module
    models derivation.
- **Implementer (done, #332):** every chunk is sealed with `seal_object`,
  under a key that needs the object secret. The three owed Gherkin
  step texts were fixed in `1da5cf25`.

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

## Resolution (architect, 2026-12-15)

The ADRs are corrected and no new ADR is written. The spec and the
theorem were right.

**What ADR-003 Rev 2 decides:**
- **Two-stage derivation.** `sys_key = HKDF(master[e], object_id)`, then
  `DEK = HKDF(sys_key ‖ object_secret, object_id)`.
- **The object secret:**
  - for a chunk, a convergent keyed hash of its plaintext, scoped by the
    tenant root (per-tenant dedup, the default) or by a public constant
    (cross-tenant dedup, opt-in);
  - for a delta payload, a CSPRNG value.
- **Inline content** is sealed as a chunk.
- **Storage of the secret.** It exists only wrapped under `K_t`, and is
  copied as an opaque blob through replication, the hydrator and
  ADR-040's stores.

**An adversary review of the first draft** found:
- **Two blocking problems**, both fixed:
  - the composition store could hold secrets in the clear;
  - ADR-042's `fetch_dek` could not work under a single-stage derivation.
- **Should-fix items**, now stated in ADR-003's Consequences:
  - re-encryption on master-key rotation needs tenant participation;
  - the tenant root is tenant key material, and a captured root is not
    recovered by KEK rotation;
  - inline content needed a DEK assignment;
  - six artifacts still stated the Rev 1 model.

**Owner decision (2026-12-15):** per-tenant dedup is the default, and
cross-tenant dedup is opt-in. The analyst step amends I-K10, D12 (b) and
A-K4 to match.

**Found by the review, older than this work, and not decided here:**
- ADR-030 sends "delta with chunk_ref (no payload)". ADR-017 says tenant
  attribution is protected because chunk references sit inside the
  encrypted payload.
- If chunk references are system-visible, ADR-017's no-attribution claim
  is already false.
- That question is open for the architect and the analyst. Rev 2 does
  not depend on its answer, because the wrapped secret is opaque wherever
  the reference sits.

## Analyst step (2026-12-15)

`theorem.md` §7 G37 records the change. No clause changed. No invariant
was added, and the count stays 215.

**Inferences, stated rather than asked:**
- The tenant root needs no invariant of its own. The glossary defines it
  as tenant key material, which puts it under `I-K15`'s crypto-shred
  cache TTL. `I-K20` now names it among the secrets that migration
  re-wraps.
- `I-K3` states the property (the DEK cannot be derived without the
  tenant KEK), not a mechanism. ADR-003 Rev 2 is one mechanism that meets
  it.

**Owed to the implementer.** These are Gherkin step texts whose bindings
live in `crates/kiseki-acceptance`, so changing the text could unbind a
step. They still state the old model:
- `specs/features/chunk-storage.feature:12-13`: "cross-tenant dedup
  enabled (default)" and "opted out (HMAC chunk IDs)";
- `specs/features/external-kms.feature:79`: "unwrapped derivation
  parameters".

**Decided (2026-12-15, owner): the older attribution question.**
Attribution is declassified explicitly (`theorem.md` §7 G38):
- D12 states that structure is common to `E` and `E'`;
- ADR-017 Rev 2 promises that content stays hidden, while refcount and
  attribution are visible.

## Owner decisions for the implementer (2026-12-16)

Reading the code for #332 found its prerequisites unbuilt: no tenant KEK
on the data path (`TenantKmsProvider` has no production caller, #346; since 2027-01-01 a tenant can have a key of its own, ADR-028 rev 3),
no tenant root (#110), chunk references that carry no secret
(`Composition.chunks: Vec<ChunkId>`), and delta payloads stored
unencrypted (`DeltaPayload.ciphertext` holds plaintext encodings), so
I-K3 is unbuilt too. Decided:

- **Tenant KEKs (Internal mode)** live in a second Raft group inside
  `kiseki-keyserver`, with its own log, sealing key and data directory.
  External providers (ADR-028) remain the path for tenants that need an
  independent key domain. ADR-028 §6 amended: one process is not an
  independent compromise domain.
- **Scope:** chunks and deltas together, one programme.
- **No migration.** Pre-production; clusters are wiped at cutover. A Rev 1
  envelope is refused with a typed error, never misread.

Phases, each from a failing test:
1. Tenant key group in `kiseki-keyserver`: per-tenant KEK and tenant
   root (root stored only wrapped under the KEK), delivered over mTLS to
   `fabric` certificates only.
2. `kiseki-crypto`: Rev 2 two-stage derivation; chunk secret from the
   tenant-root scope key; object-secret wrap with `object_id` as AAD;
   dedup key from the tenant root (#110). Mutant: drop the object secret.
3. Chunk references carry the wrapped secret through deltas, Raft, the
   hydrator, the composition store, views and readers.
4. Delta payloads sealed (I-K3): per-delta CSPRNG secret wrapped in the
   delta's envelope.
5. Gateway and server wiring: tenant KEKs fetched and cached under
   I-K15's TTL; fail closed without them.
6. Harness, compose, docs, the `@lemma:I-K4` scenario, obligation rows
   (I-K4, I-K3, I-K10, I-T3), mutants, Tier 2.

## Phase 1 design (implementer, 2026-12-16)

Within ADR-028 and ADR-044 rev 3; nothing here contradicts them.
- **Delivery, not remote wrap.** ADR-028's cache table: Internal mode
  caches the 32-byte KEK on the node and fetches it from the tenant key
  Raft store on a miss. The keyserver delivers KEKs to `fabric`
  certificates only, as it does master keys.
- **The tenant root lives next to the KEK**, wrapped under the current
  KEK with the tenant id as AAD (ADR-044 rev 3 says "stored only wrapped
  under the tenant KEK" but not where). KEK rotation re-wraps it
  (`I-K20`); the root itself never changes.
- **One group per keyserver process, one Raft port.** The tenant group
  registers on the same multiplexed Raft listener as the system group,
  under its own group id, with its own log directory
  (`raft/tenantkeys`) and its own at-rest sealing domain.
- **Commands:** create a tenant (first committed create wins; later ones
  are no-ops), rotate a tenant's KEK, shred a tenant. Shred removes the
  KEKs and the wrapped root from the state machine and leaves a
  tombstone, so a shredded tenant id cannot be re-created.
- **Shred does not erase the KEK from disk** (old log entries, fjall
  files): GH #362, owed under I-K5.

**Lean (owner asked, 2026-12-16).** Phase 1 touches nothing Lean models.
- Phase 2: if moving the dedup key to the tenant root (#110) or the
  per-tenant default changes `key_epoch_dedup_kernel.rs`, the Anneal unit
  `inplace_key_epoch_dedup_kernel` must be re-verified (`make
  verify-lean`) and its `Spec.lean` updated with the code.
- Phase 6: I-K4 ENFORCED needs the two-stage derivation as a pure kernel
  under an Anneal unit plus a kernel ⇒ `I_K4` bridge in
  `verification/theorem/`; today `BridgeKeyEnvelopeSeparation` assumes
  the derivation half. Attempted there; WIRED is #332's done-when.
- The theorem's reference model already uses Rev 2's derivation;
  `rev1_breaks_N` is unaffected.

## Phase 1 done: the tenant key group (2026-12-16)

`crates/kiseki-keymanager/src/tenant_keys.rs` (`TenantKeyGroup`,
`TenantKeys`), `tenant_grpc.rs` (`TenantKeyStoreService`, new in
`key.proto`), and the keyserver running both groups on one multiplexed
Raft listener. Each tenant: KEK epochs plus a CSPRNG root wrapped under
the newest KEK with the tenant id as AAD. Node side:
`keyserver_client::ensure_tenant_keys`.

Tests, failing first (the API did not exist):
- `tests/tenant_key_group.rs`: created once, survives restart, never on
  disk in plaintext (KEK and root); KEK rotation keeps the root and the
  old KEK; shred removes keys, refuses re-creation, spares other tenants;
  three members agree.
- `tests/keyserver_binary.rs`: delivered to `fabric` only (tenant,
  keyserver and role-less certificates get PERMISSION_DENIED on all
  three RPCs), same keys after restart; three keyserver processes share
  one Raft port for both groups and serve identical tenant keys.

Mutants, both killed and reverted: `require_fabric` admitting any
certificate (the delivery test failed); shred without a tombstone (the
shred test failed).

Not done here: KEK rotation over gRPC (admin path), and shred erasure
on disk (GH #362). Nothing calls `ensure_tenant_keys` yet; phase 5 wires
it.

## Phase 2 done: Rev 2 derivation in `kiseki-crypto` (2026-12-16)

`crates/kiseki-crypto/src/object_key.rs`: the two-stage DEK and its
convergent nonce (`derive_object_dek_and_nonce`), `seal_object` /
`open_object`, the chunk secret under a scope key from the tenant root
or the cross-tenant constant (BLAKE3 and FIPS profiles), the delta
secret and object id from the CSPRNG, and `tenant_dedup_key` from the
tenant root (#110's derivation; callers still pass the master-derived
key until phase 5).

Tests, failing first (`tests/object_key.rs`, 6): neither the master key
nor the secret alone opens an object; the DEK and nonce depend on both;
secrets converge within their scope only, in both profiles; the dedup
key comes from the root and is separated from the scope key; a Rev 1
envelope is refused; random secrets and ids do not repeat.

Mutant `verification/mutants/I-K4.patch` (the secret dropped from the
second stage) is killed by two of them.

**Lean: nothing to re-verify.** `key_epoch_dedup_kernel.rs` and
`derive_chunk_id` are unchanged; the chunk id is still `H` or keyed `H`
of the plaintext. The I-K4 kernel and bridge stay a phase 6 option.

No production caller yet: `seal_envelope` (Rev 1) still seals every
chunk. Phases 3 to 5 switch it.

Follow-up the same day: phase 2 had also listed the object-secret wrap,
first missed. `wrap_object_secret` / `unwrap_object_secret`: AES-GCM under
the tenant KEK, AAD = label + object id, blob = KEK epoch + nonce +
ciphertext + tag (68 bytes). Test `object_secret_wrap_is_bound_to_the_kek_and_the_object_id`
failed first; a mutant dropping the object id from the AAD is killed by it.

## Phase 3 design (implementer, 2026-12-16)

ADR-003 Rev 2 fixes the semantics: the writer attaches the wrapped secret
to the chunk reference in its delta, and every copy carries it opaque.
The representation:
- **One type, `kiseki_common::ChunkRef { chunk_id, wrapped_secret }`**,
  replacing bare `ChunkId` in `DeltaHeader.chunk_refs`,
  `AppendDeltaRequest.chunk_refs`, the Raft `LogCommand` and intent items,
  and `Composition.chunks`. A parallel vector of blobs would touch about
  as many sites, and nothing would keep it aligned with the ids.
- **Proto:** the spec already names this concept, `message ChunkRef` in
  `composition.proto`. It moves to `common.proto` (same package, same
  full name, no wire change for composition) and gains
  `bytes wrapped_secret = 4`; `log.proto`'s `repeated ChunkId chunk_refs`
  become `repeated ChunkRef`. No migration (owner decision).
- **Refcounting, GC, placement and routing keep using the id only.** The
  blob is copied, never read, by the log, hydrator, composition store,
  views and chunk cluster.
- **Until phase 5 the blob is empty**: no writer holds a tenant KEK yet.
  Phase 5 makes a missing blob a refused read and a refused write.

## Phase 3 done: chunk references carry the wrapped secret (2026-12-16)

`kiseki_common::ids::ChunkRef { chunk_id, wrapped_secret }` replaces bare
ids in `DeltaHeader.chunk_refs`, `AppendDeltaRequest`, the Raft
`LogCommand` variants and intent items, the gRPC log protocol
(`common.proto` `ChunkRef` gains `wrapped_secret = 4`; `log.proto` carries
`repeated ChunkRef`), and `Composition.chunks`. Refcounting, GC, the slab
compactor, the gateway read plan and the admin API take `chunk_id` only.
`Debug` prints the blob's length, never its bytes.

Tests, failing first (the type did not exist):
- `kiseki-log/tests/chunk_ref_secret.rs`: a Raft-committed, fjall-backed
  delta returns each blob byte for byte; two tenants' references to one
  chunk differ only in the blob.
- `kiseki-composition/tests/chunk_ref_secret.rs`: the hydrator copies
  create and update references, blobs included, and the fjall
  composition store returns them after a reopen.
- `kiseki-proto` round-trip and contract tests now carry a 68-byte blob.

**Audit of copies.** No code rebuilds a `ChunkRef` from a bare id. Two
production sites create references without a secret, both phase 5
writers: the gateway write path (`mem_gateway.rs`, `new_chunk_refs`) and
multipart completion (`composition.rs`, `complete_multipart`; parts hold
ids only). `ChunkRef::without_secret` is the marker: phase 5 removes it
from production code.

The intent-sync transport (proto round trip) is exercised with
non-empty blobs (`intent_sync.rs` round-trip test). Views hold no chunk
references. The chunk cluster reads ids only.

**Equality includes the blob.** The only production comparisons of whole
references are the two "already at target state" idempotency checks
(`CompositionStore::update`, the hydrator's update apply): a replayed
update carries the same blob and is skipped; a new wrapping of the same
chunk is written.

**Decision (owner, 2026-12-16): phases 3 to 5 land as one unit.** From
phase 3 until phase 5 the writers store references without a secret and
nothing refuses them, against the fail-closed decision. Accepted as a
deferral inside this set only: no merge of `parity/phase-24` to `main`,
and no Tier 2 run counted as evidence for #332, until phase 5 makes a
missing secret a refused write and a refused read.

## Phase 4 design (implementer, 2026-12-16)

Owner decision: every delta payload is sealed, system-authored ones
included (I-K3 as written; recorded in `enforcement-parity.md`).
- **Format** (`kiseki_crypto::delta_payload`, committed `d2752d74`): magic,
  CSPRNG object id, system epoch, the wrapped secret, AEAD body; unsealed
  bytes refused.
- **Boundary in `kiseki-composition`, crypto-free** (`module-graph.md`:
  composition depends on common, log and chunk only): a
  `DeltaPayloadCodec` trait (seal and open by tenant), a `SealedLog`
  decorator over `LogOps` that seals every append and intent with the
  request's tenant and forwards every other method explicitly, and the
  hydrator opening a payload before it decodes one. Only the five
  decoded operations are opened; Rename, SetAttribute and Finalize are
  not decoded and are not opened.
- **The Rev 2 codec lives in `kiseki-gateway`**, which already depends on
  `kiseki-crypto`, over a key-source trait phase 5 implements.
- **Hydrator outcomes** (I-CP6): key unavailable is a transient skip
  (stall, never advance; G35c fixed first, `a219c1dd`); a shredded
  tenant is a permanent skip (its data is unreadable by design, (N)'s
  shred line); an unsealed or undecryptable payload is a permanent skip
  as a decode error (I-CP6 (b)).
- **Write side:** a seal failure fails the append (fail closed), with
  new typed `LogError` variants.
- Server wiring (decorating the log handle the gateway, admin API and
  compactor write through; the hydrators' codec; the view stream
  processor's `decrypt` callback) is phase 5.

## Phase 4 done: delta payloads sealed (2026-12-16)

- **Format** (`kiseki_crypto::delta_payload`, `d2752d74`): 6 tests, failing
  first. Mutant `verification/mutants/I-K3.patch` (DEK ignores the
  wrapped secret) survived the five API-refusal tests: `open` fails at
  the unwrap before the DEK matters. Killed only by
  `the_master_key_holder_cannot_derive_the_dek`, which plays the
  master-key holder and derives DEKs from guessed secrets.
- **Boundary** (`kiseki_composition::sealing`): `DeltaPayloadCodec`,
  `SealedLog` (seals plain, forwarding, chunk-and-delta and intent
  appends with the request's tenant; forwards the other 20 methods
  explicitly), and the hydrator's open step (`with_codec`). New typed
  errors `LogError::TenantKeyUnavailable` (retriable, UNAVAILABLE) and
  `LogError::TenantShredded` (permanent, FAILED_PRECONDITION); hydrator
  skip reasons `tenant_key_unavailable`, `tenant_shredded`,
  `unsealed_or_undecryptable`.
- **Codec** (`kiseki_gateway::delta_codec::Rev2DeltaCodec` over
  `DeltaKeySource`): keys chosen by the header's epochs, so payloads
  sealed before a master-key or KEK rotation open.

Tests, failing first: `kiseki-composition/tests/sealed_deltas.rs` (5:
appends and intents reach the log sealed, without the file name, and
hydrate; an append without the tenant key, or for a shredded tenant, is
refused and nothing reaches the log; an unsealed payload is a permanent
skip, not decoded; an unavailable key stalls and applies when the key
returns; a shredded tenant's delta is a permanent skip);
`kiseki-gateway/tests/delta_codec.rs` (3). Mutants killed and reverted:
intents forwarded unsealed; an unavailable key mapped to a permanent
skip.

Prerequisite fixed first: G35c (`a219c1dd`), the hydrator no longer
advances past a delta after its retry budget, so a keyserver outage
stalls a follower instead of losing acknowledged writes.

**Not wired (phase 5):** no production log handle is wrapped in
`SealedLog`, no hydrator gets a codec, `DeltaKeySource` has no production
implementation, and the view stream processor's `decrypt` callback is
untouched. Production still writes and reads plaintext payloads, inside
the phases 3 to 5 deferral.

**Noted, not acted on:** an intent re-put after a retry is sealed
again, so its payload bytes differ between attempts. Intent dedup keys on
the perspective sequence (`state_machine.rs` `dedup_contains`); nothing
compares payload bytes (checked by grep), so this changes nothing today.
The idempotency-key index is unbuilt (ADR-047 MF-4,
`intent_committer.rs:126`); if it is built to compare payloads, sealing
breaks it.

## Phase 5 plan (implementer, 2026-12-16)

Steps, each from a failing test and its own commit:
- **5a. Tenant key cache** (`kiseki-gateway`): per tenant, the KEK epochs and
  the unwrapped root, fetched on a miss through a fetcher trait and held
  for I-K15's TTL. Implements `DeltaKeySource`. The server's fetcher calls
  `keyserver_client::ensure_tenant_keys` (creates a tenant's keys on first
  use).
- **5b. Delta sealing wired:** the server wraps the log handle the gateway,
  admin API and slab compactor write through in `SealedLog`; every
  hydrator gets the codec; the view stream processor's `decrypt` opens.
- **5c. Chunks under Rev 2:** the gateway derives the chunk id with the
  tenant-root dedup key (#110), the chunk secret under the tenant-root
  scope key, seals with `seal_object`, and attaches
  `wrap_object_secret(KEK, chunk_id, secret)` to the `ChunkRef`; inline
  content and multipart parts alike. Reads unwrap by the blob's KEK epoch
  and open with `open_object`.
- **5d. Fail closed:** production stops creating `ChunkRef::without_secret`;
  a read of a reference with no secret, and an unsealed payload, are
  refused. This ends the phases 3 to 5 deferral.

Inferences, stated rather than asked:
- **Dev mode.** Under `KISEKI_DEV_INSECURE_MASTER_KEY=1` (no keyserver)
  tenant keys are derived from the dev constant and the tenant id: fixed,
  public, development only, behind the same flag as the master key (#109
  owner decision). With a keyserver configured the flag is ignored, as
  today.
- **TTL.** I-K15 makes the TTL per tenant within [5 s, 300 s]; no
  per-tenant setting exists, so one `KISEKI_TENANT_KEY_TTL_SECS` (default
  60, clamped) applies to all. Per-tenant configuration stays owed.
- **Master key epochs.** The gateway holds one master key; rotation after
  boot is #358. A payload or chunk naming another epoch is
  `KeyUnavailable` until #358 lands.
- **Cross-tenant dedup** (opt-in per ADR-003 Rev 2) has no namespace or
  tenant setting today; every tenant gets the per-tenant scope. Opt-in
  stays owed.
- **ADR-042 `fetch_dek`** is unbuilt (returns `keymanager_not_wired_in_phase_2`),
  so no DEK leaves the server; nothing to change there.

### 5a and 5b done (2026-12-16)

- **5a:** `kiseki_gateway::tenant_key_cache` (I-K15 TTL clamped to [5 s,
  300 s], `KISEKI_TENANT_KEY_TTL_SECS`, default 60; an expired entry never
  covers a failed fetch; a shred evicts; an unknown KEK epoch refetches
  once). Server fetchers in `kiseki-server/src/tenant_keys.rs` (keyserver,
  dev-insecure, unconfigured). 5 + 2 tests; mutants killed: entries never
  expire; stale entry served when a refetch fails.
- **5b:** the runtime wraps every writer in `SealedLog` (composition
  store, so all gateway writes; admin API; slab compactor) and gives the
  hydrator registry the codec. `LogGrpc` keeps the raw log, because
  forwarded appends arrive sealed. The master key lives in a slot shared
  by the gateway and the codec's key source.
- **Found while wiring:** a follower forwards the request it built
  (`log_bridge::emit_chunk_and_delta_forwarding_to` clones it before the
  local attempt), not `SealedLog`'s sealed copy, so forwarded payloads
  would have been committed unsealed. Fixed by `SealedForwarder`, which
  wraps the gateway's `ProxyAppendForwarder`; failing test
  `a_forwarded_append_reaches_the_leader_sealed`.
- **Not a reader after all:** the view stream processor runs with
  `NoopHandler` in production and never reads payloads;
  `DecryptingHandler` has no production caller.
- `make`: 2,785 + 120 tests, 252 smoke scenarios (servers seal against a
  real keyserver).

### 5c and 5d done (2026-12-16): the phases 3 to 5 deferral ends

- **5c, chunks under Rev 2** (`kiseki-gateway`): the write path derives
  each chunk id with the tenant-root dedup key (#110), the chunk secret
  under the tenant scope key, seals with `seal_object` and puts the
  secret, wrapped under the current KEK, on the `ChunkRef`. This covers
  inline content, the chunk tier and multipart parts, which now carry the
  wrapped secret to completion (`upload_part` takes a `ChunkRef`; the
  tenant comes from `multipart_namespace`). The read path unwraps by the
  blob's KEK epoch and opens with `open_object`. The server wires the
  keyserver-backed tenant key cache. `InMemoryGateway::new`, the
  test and embedded constructor, uses `InProcessTenantKeys`: random,
  never persisted, never shredded.
- **5d, fail closed:** no production code creates
  `ChunkRef::without_secret` (checked by a scan of non-test source; the
  constructor remains for tests). The gateway refuses a reference with
  no secret, a gateway with no tenant key source refuses every chunk
  write and read, and hydrators refuse unsealed payloads (5b). Rev 1 data
  is unreadable, per the no-migration decision.
- **Tests:** `kiseki-gateway/tests/rev2_chunks.rs` (5): round trip with
  68-byte wrapped secrets; the master key alone does not open a stored
  envelope, and the KEK-unwrapped secret does; dedup confined to a
  tenant; a shredded tenant's reads return `NotFound`; a stripped
  reference is refused. Mutant killed: the write and read paths reverted
  to Rev 1 (`seal_envelope`/`open_envelope`), caught by
  `the_master_key_alone_opens_no_chunk`. The keyless-gateway unit test now
  also asserts that a master key without tenant keys refuses writes.
- `make`: 2,790 + 120 tests, 252 smoke scenarios; the smoke servers write
  and read Rev 2 chunks against a real keyserver.

Found and fixed on the way:
- **Dedup was not confined per tenant.** The server derived one dedup key,
  for `bootstrap_tenant`, from the master key and installed it for every
  tenant. The master-derived key is removed (`with_dedup_policy` and
  `install_master_key` no longer take one); chunk ids key on each
  tenant's root. `kiseki_crypto::hkdf::derive_tenant_dedup_key` now has no
  production caller.
- **My own wiring gap:** the first 5c `make` failed 6 smoke scenarios
  with "this gateway has no tenant key source": 5b gave the codec the
  cache but not the gateway. No unit test could catch it; the real
  servers did. Phase 6's `@lemma:I-K4` scenario should assert on a running
  server, not on the gateway alone.

Noted, not fixed:
- **Plaintext decrypt cache** (`KISEKI_DECRYPT_CACHE_TTL_MS`, default 30 s,
  F-CC3) is keyed by chunk id and outlives a shred by up to its TTL, on
  top of the tenant key cache's TTL. At the I-K15 maximum (300 s) the
  worst case is 330 s, over I-K15's bound. To settle in phase 6: cap the
  sum, or flush the cache on a shred verdict.
- **`kiseki_keymanager::rewrap_worker`** re-encrypts with Rev 1 calls and
  cannot handle Rev 2 chunks, which need each reference's secret. It has
  no production caller; master-key rotation is #358.
- **Cross-tenant dedup opt-in** (ADR-003 Rev 2) still has no setting;
  every tenant gets the per-tenant scope.

## Phase 6 (2026-12-16)

- **Decrypt-cache window fixed** (noted under 5c). The theorem's shred
  line holds after τ+β, β the larger of the I-K15 and I-CC12 bounds; a
  plaintext entry filled through a still-cached key could outlive the
  key entry by its own 30 s. Each plaintext entry now expires at the
  earlier of its TTL and the expiry of the tenant key entry that opened
  or sealed it (`TenantKeyCache::tenant_until` / `kek_until`). Failing
  test first: `cached_plaintext_does_not_outlive_its_key_entry`
  (served from the cache after a shred before the fix).
- **`@lemma:I-K4` scenario** (`key-management.feature`, "Holding the
  master key does not open a tenant's data"): a running node with a 5 s
  tenant key TTL and no plaintext cache writes and reads back an object;
  the keyserver stops; the node stays ready (master key held), and once
  its tenant keys expire a GET returns 503. Mutant: the gateway sealing
  and opening with the Rev 1 calls (master key only): the GET returned
  200 and the scenario failed. A first, unfaithful version of that
  mutant still unwrapped the secret through the KEK and so would have
  survived; the recorded one skips tenant keys on read, as Rev 1 did.
- **I-T3 is not met by #332 alone.** #332 closes the master-key half.
  One server process holds every tenant's KEK it serves (Internal mode,
  ADR-028's stated trade-off), against Ax-K and I-T3's "shared system
  processes". Filed #364 for an architect decision; the row stays
  UNBUILT against it.
- **Shred has no operator path for Internal mode.** `kiseki-admin keys
  shred` records an audit event only; nothing calls `ShredTenantKeys`.
  Filed #363.
- **I-K3 has no obligation row:** it is a refinement (ρ, I-K3→I-L7) in
  the lemma index, not a safety lemma. Its evidence goes in the family
  table.
- Docs: `docs/admin/key-management.md` (key hierarchy and key-manager
  sections re-checked against the code; it still claimed no keyserver
  binary existed) and `docs/api/environment.md`
  (`KISEKI_TENANT_KEY_TTL_SECS`).

