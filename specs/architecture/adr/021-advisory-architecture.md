# ADR-021: Workflow Advisory Architecture

**Status**: Accepted (implemented, 51/51 BDD scenarios pass)
**Date**: 2026-04-17
**Context**: ADR-020 analyst-level decision; this ADR commits the architecture (crate shape, runtime isolation, advisory-to-data-path coupling, protobuf + intra-Rust boundaries).

## Decision

Three structural commitments that, together, make the analyst-level
invariants in ADR-020 enforceable at compile time and at runtime.

### 1. Advisory is a separate crate with an isolated runtime

- New Rust crate `kiseki-advisory`, located at `crates/kiseki-advisory/`.
- Compiled into `kiseki-server` but runs on a **dedicated tokio
  runtime** with its own thread pool, separate from the data-path
  runtime. Configured via `kiseki-server` at process start.
- All advisory ingress (`AdvisoryStream`, `DeclareWorkflow`,
  `PhaseAdvance`, telemetry subscriptions) is accepted on a separate
  gRPC listener from the data-path gRPC listeners.
- Advisory-audit emission uses `kiseki-audit`'s existing tenant-shard
  path but with its own bounded queue and drop-and-record-on-overflow
  policy (no awaits out of the advisory runtime into the data path).
- **Structural enforcement of I-WA2**: data-path crates do not depend
  on `kiseki-advisory` in their Cargo manifests. The only way an
  advisory event can affect data-path behaviour is through
  well-typed domain-level preferences (see §3), which the data path
  treats as advisory hints — never as preconditions.

### 2. Shared domain types live in `kiseki-common`

A small set of enums and structs representing "the advisory context
of one operation" is declared in `kiseki-common` (already a dependency
of every context). This lets data-path crates accept an
`Option<&OperationAdvisory>` on their operations without pulling in
the advisory runtime.

```text
kiseki-common        (domain types: WorkflowRef, OperationAdvisory, enums)
  ↑
kiseki-{log,chunk,composition,view,gateway-*,client}
  (accept Option<&OperationAdvisory>, use for preferences only)

kiseki-advisory      (runtime, router, budget, audit emitter)
  ├── depends on kiseki-common
  ├── depends on kiseki-audit
  └── depends on kiseki-proto (for WorkflowAdvisoryService)
  ↑
kiseki-server        (wires advisory runtime to each context)
```

**Cycle-free**: no data-path crate depends on `kiseki-advisory`; the
runtime wiring happens only in the `kiseki-server` binary.

### 3. Pull-based advisory lookup (not push into the data path)

When a data-path request arrives carrying a `workflow_ref` header:

### 3.a Header mechanism

The `workflow_ref` is carried as a **gRPC metadata entry**, not as a
protobuf field on any data-path message. Concrete binding:

- Metadata key: `x-kiseki-workflow-ref-bin` (binary metadata, per
  gRPC convention for raw-bytes values)
- Metadata value: the raw 16-byte `WorkflowRef` handle
- All data-path protos remain **unchanged** — this is the
  structural payoff that makes I-WA2 tractable (data-path code
  stays advisory-unaware).
- A gRPC interceptor in `kiseki-server` lifts the header into a
  request-scoped context at ingress. The context is accessed by
  each data-path handler through a small `kiseki-common` helper
  (`CurrentAdvisory::from_request_context()`), which returns an
  `Option<OperationAdvisory>` by calling `AdvisoryLookup::lookup_fast`.
- For intra-Rust calls (e.g., native client's native API path),
  the same helper reads from a task-local set by the caller. The
  native client's `WorkflowSession` handle scopes this automatically.
- For external protocols (NFS, S3) the HTTP-level header is
  `x-kiseki-workflow-ref` (plain, hex-encoded), translated by the
  protocol gateway into the gRPC binary metadata entry
  `x-kiseki-workflow-ref-bin` before forwarding to any internal
  gRPC service. This keeps external clients unaware of gRPC
  conventions.
- No data-path proto file contains `workflow_ref`. Any future
  attempt to add it is rejected at architecture review.

1. The `kiseki-server` gRPC interceptor extracts `workflow_ref` and
   stores it in the request context.
2. The data-path operation (e.g., `WriteChunk`) optionally consults
   `CurrentAdvisory::from_request_context()` to obtain an
   `Option<OperationAdvisory>`.
3. The data-path code may, synchronously and fallibly, call
   `AdvisoryLookup::lookup_fast(workflow_ref) -> Option<OperationAdvisory>`
   with a strict bounded deadline (≤ 500 µs, configurable, default
   200 µs). The method name carries the contract: implementations
   MUST NOT block, allocate on the happy path, or call non-O(1)
   functions.
3. On timeout, unavailability, or cache miss the lookup returns
   `None`. The data-path code proceeds exactly as it would for an
   operation without any `workflow_ref`.
4. There is no blocking wait, no retry, and no propagated error.
   The lookup is a hot-path cache read (see §4 below).

This guarantees **I-WA2** structurally: the data path cannot be
stalled or corrupted by the advisory subsystem. At worst, advisory
context is unavailable and steering quality degrades.

### 4. Advisory state shape and hot path

`kiseki-advisory` maintains three bounded in-memory caches keyed by
workflow:

| Cache | Contents | Size bound | Eviction |
|---|---|---|---|
| **Workflow table** | `(workflow_id) → { mTLS-identity, profile, current_phase, budgets, TTL }` | policy-bounded max concurrent workflows per workload × total workloads | TTL + End |
| **Effective-hints table** | `(workflow_id) → OperationAdvisory` (latest accepted hints, merged across phase) | 1 row per active workflow | replaced on new accept |
| **Prefetch ring** | per-workflow ring buffer of accepted prefetch tuples | `max_prefetch_tuples_per_hint × in-flight phases` | FIFO on cap |

Reads from the data path hit the effective-hints table (O(1)).
Writes into these caches happen on the advisory runtime only.
Cross-thread access uses `arc-swap` (snapshot-read, copy-on-write)
so the data-path read never takes a lock held by the advisory
runtime.

### 5. gRPC service shape

One new service, `WorkflowAdvisoryService`, on its own gRPC listener.
Unary: `DeclareWorkflow`, `EndWorkflow`, `PhaseAdvance`,
`GetWorkflowStatus` (for admin/debug within caller's own scope).
Bidi streaming: `AdvisoryStream` (hints in, telemetry out over the
same stream, multiplexed). Unary: `SubscribeTelemetry` (server-stream
variant for callers who don't want to send hints).

Full schema in `specs/architecture/proto/kiseki/v1/advisory.proto`.

### 6. Control-plane integration

New Go package `control/pkg/advisory`:
- Policy CRUD for profile allow-lists, budgets, opt-out state per
  org/project/workload. Inheritance computed server-side; effective
  policy returned to `kiseki-advisory` via existing `ControlService`.
- Opt-out state transitions (`enabled`/`draining`/`disabled`) are
  Raft-backed in the existing control-plane state store.
- Federation does NOT replicate workflow state (ephemeral, local).
  It DOES replicate policy (existing async config replication path).

### 7. k-anonymity bucketing: concrete algorithm

For pool/shard saturation signals that incorporate cross-workload
aggregate:

1. Compute aggregate metric `A` over all contributing workloads on
   the pool/shard.
2. Count distinct contributing workloads `k`.
3. If `k ≥ 5` (policy-configurable minimum): return
   `severity = bucket(A)`; retry-after = `bucket(compute_retry(A))`.
4. If `k < 5`: return `severity = bucket(A_caller_only)`;
   retry-after = `bucket(compute_retry(A_caller_only))`. The
   response **shape is identical** to the `k≥5` case; only the
   value of the neighbour-derived component is replaced by a
   sentinel bucket (`ok`, regardless of true aggregate) chosen to
   minimize caller utility of detecting the substitution.

Bucket function: fixed set `{ok, soft, hard}` for severity,
`{<50ms, 50-250ms, 250-1000ms, 1-10s, >10s}` for retry-after.

### 8. Covert-channel hardening: concrete widths

- **Rejection response timing**: every advisory rejection path (hint,
  subscription, declare, phase) pads response emission to the next
  100-µs boundary *after* a fixed minimum of 300 µs. Enforced by a
  common `emit_bucketed_response` helper in `kiseki-advisory`.
- **Telemetry message sizes**: protobuf messages padded to one of
  `{128, 256, 512, 1024}` bytes with a `reserved bytes padding` field
  repeated to the target size. Selection uses the nearest bucket
  ≥ actual size.
- **Error codes**: every rejection caused by authorization or
  scope violation returns the `SCOPE_NOT_FOUND` code with the same
  message payload, regardless of whether the cause was "unauthorized"
  or "absent". Internal audit records carry the true reason.
- **gRPC status code**: `WorkflowAdvisoryService` MUST return gRPC
  status `NOT_FOUND` (code 5) for every `SCOPE_NOT_FOUND` case. Using
  `PERMISSION_DENIED` (code 7) or `UNAUTHENTICATED` (code 16) on
  authorization failures would leak the distinction via the gRPC
  trailers, defeating the canonicalization above. All gRPC clients
  and middleware expose the status code, so this is not a
  "docs-only" rule — it is enforced by an integration test at
  Phase 11.5 exit that compares status-code distributions across
  authorized-absent and unauthorized-existing cases.

### 9. Phase-history compaction format

Per workflow, keep the last 64 phase records in the workflow table
(ring buffer of `PhaseRecord { phase_id, tag_hash, entered_at,
hints_accepted_count, hints_rejected_count }`). On eviction, the
evicted record is rolled up into a per-workflow
`PhaseSummary { from_phase_id, to_phase_id, total_hints_accepted,
total_hints_rejected, duration_ms }` audit event emitted to the
tenant audit shard. The summary replaces all evicted individual
records in audit history.

## Alternatives considered

1. **Put advisory code inside each data-path crate behind a feature
   flag.**
   Rejected: tight coupling; impossible to guarantee I-WA2 (hot
   data-path code lives in the advisory lifecycle), and per-crate
   feature flags multiply combinatorics of build variants.

2. **Separate OS process for advisory runtime, IPC'd from
   kiseki-server.**
   Rejected: IPC adds serialization cost on the hot-path lookup
   (§3) and complicates deployment (another process per node). The
   isolated-tokio-runtime pattern gives enough blast-radius
   reduction at much lower overhead.

3. **Define advisory traits in a new tiny crate `kiseki-advisory-api`
   separate from `kiseki-common`.**
   Considered. Rejected for now: the advisory domain types
   (`OperationAdvisory`, enums) are small, stable, and already
   conceptually part of the shared vocabulary (Workflow, Phase,
   AccessPattern appear in ubiquitous-language.md). Adding a
   one-concept crate adds build-graph overhead without payoff. Can
   be split out later if the type set grows.

4. **Push hints directly into each context via per-context channels
   (no `OperationAdvisory` aggregation).**
   Rejected: spreads fan-out logic across every context and makes
   I-WA11 (target-field restriction) and I-WA16 (size cap)
   harder to enforce. Centralizing in `kiseki-advisory` and passing
   an already-validated bundle simplifies data-path code.

### 10. Schema versioning

`advisory.proto` ships as `kiseki.v1`. Forward-evolution rules:

- **Additions** (new fields, new oneof variants, new enum values)
  stay within `v1`. Unknown fields are preserved by gRPC clients.
- **Deprecations** mark fields with `reserved` after one minor
  release; old clients continue to work.
- **Breaking changes** (semantic change of a field, required
  removal) move to `v2` with a deprecation window ≥ 2 releases in
  which both versions are served.
- Advisory-policy changes in the control plane (profile allow-list
  additions, budget changes) are config, not schema — no version
  bump needed.

### 11. Padding to bucket size

`AdvisoryError.padding`, `AdvisoryServerMessage.padding`,
`TelemetryEvent.padding`, `WorkflowStatus.padding`, and
`AdvisoryAuditBody.padding` carry the variable bytes needed to hit
one of the bucket sizes {128, 256, 512, 1024, 2048 for audit bodies}.
Computation at emit time:

```
serialized_size = serialize(rest_of_message).len();
target_bucket   = smallest bucket >= serialized_size + padding_overhead;
padding_len     = target_bucket - serialized_size - varint_overhead(target_bucket);
```

`varint_overhead(N)` accounts for the two-byte (tag + length-varint)
prefix of the padding field; standard protobuf wire format.
Implementations MUST use the `kiseki-advisory::emit_bucketed_response`
helper. Property test at Phase 11.5 exit: every response on
`WorkflowAdvisoryService` is exactly one of the bucket sizes.

### 12. Telemetry as it is served (2026-12-29, rev 4 after two design reviews and two of the code; #341; lemma I-WA5)

Until now `SubscribeTelemetry` answered UNIMPLEMENTED. This section says what it answers.

**D1. Only the tenant's own use is told.** I-WA5 lets an aggregate over neighbours be exposed under
k-anonymity, "if exposed at all". It is not exposed. The review showed what §7 would have told: a
caller that moves its own use and watches the bucket change reads the neighbours' total; "too few
neighbours" shows once a write is refused; one large neighbour is seen among four small ones. So
nothing is computed from another tenant's use, §7 has no caller, and there is no `k` to set.

**D2. Two channels, one source:** the memory for files that a tenant wrote to and that are not stored
yet (`write_memory.rs`), of which one tenant gets half of the node's limit. `u` is what the tenant
holds, as a share of what it gets.

| `u` | `QOS_HEADROOM` | `BACKPRESSURE` | its `retry_after` |
|---|---|---|---|
| below 50 % | ample | ok | < 50 ms |
| from 50 % | moderate | ok | < 50 ms |
| from 75 % | tight | soft | 250–1000 ms |
| from 95 % | exhausted | hard | 1–10 s |

- `retry_after` follows from the severity and from nothing else. `pool` stays empty.
- Only NFS, a mount and the native POSIX verbs use this memory. For a tenant that writes over S3 only
  the answer is always "ample" and "ok".
- `channels` is a set. An empty one, an action other than ADD, and any other channel refuse the whole
  request, whoever asks.

**D3. Shape.** One event for each channel in each second, whether something changed or not, each of
128 bytes by its padding. The node takes one sample a second for all subscribers, and one that is slow
misses samples.

**D4. A workflow belongs to the tenant** whose certificate declared it (G53). One function finds a
workflow for a caller, and for one that is another tenant's it says what it says for none:
`NOT_FOUND`, one text. `EndWorkflow`, `PhaseAdvance`, `GetWorkflowStatus`, each message of
`AdvisoryStream` and `SubscribeTelemetry` ask it. A message without a reference, or with another one
than its stream's, ends the stream with that answer. (A stream that begins without one is
`INVALID_ARGUMENT`: it asks about nothing.) Without TLS, in the development profile, a
workflow has no owner and is everybody's.
- A lookup changes nothing. In particular it ends no workflow whose time is over.
- **The record** (`scope-violation`, I-WA8) goes to the caller's own shard and says "no such workflow
  of this tenant" in both cases, or the tenant would read there what the answer hides. Nothing else
  tells the two apart either: no metric does, because `/metrics` is open. This replaces §8's "internal
  audit records carry the true reason".
- If the record cannot be made, both cases get `UNAVAILABLE` with one fixed text.
- To end a workflow that is not there is `NOT_FOUND` too, also for a client that asks again because
  the first answer was lost.
- The caller's certificate is judged at each call and each message, and not when it connected
  (I-WA3): one that has run out is `UNAUTHENTICATED`.

**D5. Limits, each tenant's own** (I-WA7).

| What | Limit | Asked |
|---|---|---|
| calls about a workflow that the caller does not have, and advances that are refused | 1 a second, 10 at once | after the lookup, before the next two |
| calls that are recorded | 10 a second, 20 at once | after the lookup |
| of all tenants of the node together | 200 a second, 400 at once | next |
| ends of workflows whose time is over (D7), of all tenants together | 200 a second | |
| hints, over gRPC and the TCP stream together | 100 a second, by the clock | after the lookup |
| workflows | 10 at once, 10 declared a second (I-WA17) | |
| subscriptions | 4 at once | |
| streams of hints, over gRPC and the TCP stream together | 64 at once | |

- Over a limit the answer is `RESOURCE_EXHAUSTED`, without a record. Only a refused declaration and a
  fifth subscription are recorded, as `budget-exceeded`.
- The first limit does not count calls about the caller's own workflows, and what it refuses uses up
  neither of the next two. (Otherwise a tenant whose clients still hold references from before a
  restart could do nothing else.) Another
  tenant's workflow and none use it up alike.
- The limit of all tenants stays because the audit records of a node share one rate, 1000 a second (D32b), and
  the leases of the data path need it (I-WA2). To use it up takes ten tenants or more. Timed ends do
  not count for it: they would wait for as long as others are busy, or hold those up. They have a
  limit of the same size, because no more can end than are declared. Who is refused by it
  learns that the node is busy, and no more.
- Calls that are recorded wait for each other within a tenant, and for no other tenant's. Until now one
  lock was held for the whole node while a record was made. Who waits longer than 2 s gets
  `UNAVAILABLE`. Hints and `GetWorkflowStatus` do not wait.
- A record and its effect are one step, also if the client goes away meanwhile: what is on record has
  happened.
- What a tenant used up is forgotten when it has no workflow and all its limits are full again.

**D6. The TCP stream listener** takes the tenant from the certificate, refuses one that names none,
and has 10 s for the handshake. It holds 1024 connections at most, and besides them 256 handshakes, 16
of them with one address, because whoever is on the network can begin one. On both kinds of stream a
client that says nothing for 10 minutes, or takes no answer for 5 s, is cut off. The first message of
a gRPC stream has to come within 5 s. Without TLS all clients are one tenant, and share its limits.

**D7. How things end.**
- A workflow lives for the `ttl_seconds` it was declared with: 1 h if it says nothing, 24 h at most,
  and more is refused (I-WA10). Until now it kept its place for ever.
- When its time is over it is `NOT_FOUND` for everybody from that moment. Its *place* among the ten is
  free once its end is recorded as `end-workflow`. A task of its own does that, for each tenant apart
  and without the tenant's lock. After a failure it tries again a second later. If the outcome was
  unknown, the end can be on record twice, both times with the workflow's id.
- A subscription ends with its workflow, or when the caller's certificate runs out. Both are asked for
  each event. These ends are not violations and are not recorded: `NOT_FOUND` and `UNAUTHENTICATED` on
  a stream that was let in.
- An event that a client has no room for is left out. One that never reads gives its place back 5 s
  after the end. If it reads later, it finds the events that were kept and no status: the stream just
  ends.
- When the node stops, all streams end with `UNAVAILABLE`.
- Each subscription is recorded as `telemetry-subscribed` before its first event.

**D8. The data path takes no lock of the advisory service** (§4). It has read the table of workflows
under one until now, and a panic there would have reached every write with a `workflow-ref`. It gets a
copy, with owner and end of each, that is replaced as a whole. The copy is made and replaced under the
table's lock, and before `DeclareWorkflow` answers. A reference counts as valid for its owner only; one
without an owner is valid for everybody. The client is not told, and nothing depends on it (I-WA1).

**D9. What decides I-WA5.** The function that takes the sample: it is given a tenant, and reads that
tenant's bytes. The test changes a neighbour's use and compares the subscriber's events byte by byte;
the mutant reads the bytes of all.

**What stays open**
- *Revocation* (I-WA3 asks for it at each message). The list of revoked certificates is read when the
  server starts, for every listener (D29e, owed). A stream of a certificate that is revoked later goes on until the
  workflow or the certificate ends.
- *A neighbour's need can lower `u`:* when others wait for memory, a tenant's files are stored
  earlier than they would be. A tenant that keeps its use at the edge of a step sees
  that once a second. Accepted under I-WA15.
- *The data path tells more than this section:* a write that is refused because the node is full
  says so.
- `/metrics` counts the writes with a valid `workflow-ref` of all tenants together. Who can read it and
  knows its own writes learns that somebody else on the node has a workflow, as it learns there what
  else the node does. It does not tell whose.
- No limit counts heartbeats, `GetWorkflowStatus` about the caller's own workflow, or connections to
  the gRPC listener (as for the node's other gRPC listeners). They share two threads that serve
  nothing else (§1), but also the node's open files.
- Not built: opt-out (I-WA12), the other seven channels, `workload` below the tenant (G53), the fixed
  answer times of §8.
- `TelemetryBus` and `TelemetryResponse` get no events in a server, which attaches no bus. The library scenarios
  in `protocol-gateway.feature` speak of them and of a queue of requests, not of this section.

### 13. How many hints there were (2026-12-29; I-WA8, G57)

*Architect default.* A hint has no record of its own: a tenant may send a hundred a second. The node
counts them by tenant, workflow and what became of them, and once a second it leaves one record for
each count that is not zero, with the number. `batched_audit_should_emit`, which is verified, says of each count whether there is one.
The second is the node's: the budget of a tenant has its own, so one record can say more than the limit of one second.

- **Where.** In the log of the tenant's operations (ADR-009 §2, I-NG7), with surface `advisory` and operation `hint`. The outcome is
  `done` for accepted, `unavailable` for throttled and `invalid` for one that is too large or no hint at all: no payload, no type, no JSON. A gRPC
  message over 512 KiB is refused before anybody looks at it, and is not counted. The events
  of the audit log were the other choice. They share 1000 a second of a node with what must not be lost, and a tenant has up to
  as many workflows as its budget allows.
- **Whose.** Of the tenant whose certificate it is. Without TLS they are the bootstrap tenant's. The principal is `-`, because
  a count is of all who hinted. A hint that names another tenant's workflow is no hint of that workflow: it is the
  `scope_violation` event of §12 D4. The TCP stream names no workflow, so its counts have none.
- **Nobody waits.** The counting is in memory, under the lock that the budget takes anyway. When the records of a node have no room, or
  it dies, the log says of which node and time some are missing; hints of up to a second before that time are missing then too.
  When it stops in order, it takes no hint any more, and then records the last counts. What comes in
  while it starts, before its log is open, is not counted.
- **A node without a data directory** records nothing, as for every other operation.
- *Upgrade:* a node of an earlier version cannot read a segment with such records. If the node that answers is one, it says that
  this is not all, until it is upgraded. Nobody should give up a segment (`pipeline give-up`) in the middle of an upgrade. To go
  back to the earlier version, stop the node in order first: it would take what is left in the spool from the first
  such record on for damaged, and say that records are missing.

## Consequences

- Adds one Rust crate (`kiseki-advisory`), one Go package
  (`control/pkg/advisory`), one proto file
  (`proto/kiseki/v1/advisory.proto`), one data-model stub
  (`data-models/advisory.rs`).
- Adds a new phase to the build sequence (see `build-phases.md`).
- Every data-path `*Ops` trait in `api-contracts.md` gains an
  optional `advisory: Option<&OperationAdvisory>` parameter on its
  methods. Callers that don't care pass `None`.
- Isolation requires `kiseki-server` to instantiate two tokio
  runtimes. Accepted cost.
- The `arc-swap` hot-path read is the only cross-runtime coupling.
  Property-test and benchmark-verified at Phase 11 exit.

## Open items (escalated to adversary gate-1)

- Validate that §3 (pull-based lookup) cannot itself become a DoS
  surface: a malicious client pummelling `workflow_ref` headers
  causes lookups. Mitigation: lookup cache is per-node, bounded,
  and miss cost is a `None` return (no upstream RPC).
- Validate §4 (`arc-swap` snapshot) meets latency targets on the
  actual data-path hot code (FUSE read/write, chunk write, view
  read).
- Validate §8 covert-channel widths are large enough to mask actual
  work variance under realistic load.
- Confirm §9 audit summary compaction does not itself become an
  existence oracle (size of summary varies with workflow activity).
