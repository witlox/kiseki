# State machines: specs and code disagree (Phase 24 step 7)

**Status** (2027-01-02): **partly open.** 1 is settled by the merge, and 2 by G56. 3 to
8 are not settled.

**Earlier status:** Open. Raised 2026-12-16 by the step 7 capture. Code defects
found on the way are GH #373 (Raft state machines) and #374 (lifecycles).

Step 7 wrote each machine's states and transitions into
`specs/architecture/data-models/` from its owning invariant or ADR, and
read each transition in the code. Where the layers disagree:

1. **ShardState.** ADR-034 specifies `Merging` and a split refused on a
   Merging or Maintenance shard. The code never enters Merging (the
   test-only `prepare_merge` sets Maintenance instead), and split checks
   neither. `Election` and `QuorumLost` are never entered. The spec is
   right; the code is wrong (merge is refused anyway, #338).
2. **DeviceState.** I-D2 writes the chain Healthy → Degraded → Evacuating
   → Failed → Removed; the verified kernel (`crush_placement_kernel.rs`)
   forbids Failed → Removed and allows Removed only from Evacuating.
   ADR-050 names a 5-state enum (Active, Draining, …) that does not exist;
   the code has 6 states including `Warning`. A second device machine,
   `storage_admin::DeviceStatus` (Online/Draining/Offline/Decommissioned),
   is used only by tests. **Analyst:** which chain is meant; the data model
   follows the kernel until decided.
   *Decided 2026-12-29 (G56, analyst default):* the kernel's. `I-D2` names the
   states and the one way to Removed. ADR-050 rev 3 stores Healthy,
   Evacuating and Removed; Degraded and Failed have no producer.
3. **NodeState.** ADR-035 allows Failed → Degraded on recovery; the
   kernel rejects it. `cancel_drain` returns a non-draining Degraded or
   Failed node to Active.
4. **AdvisoryState.** The kernel lets a cluster admin go Enabled →
   Disabled directly, skipping Draining; I-WA12 does not list that edge.
5. **Hydrator.** I-CP5b (Proposed) says the operator can clear one
   shard's halt via the admin RPC; none exists, and the halt clears only
   by a wipe. ADR-040 §D6.2 (the base install that would clear it) is
   UNBUILT (#370).
6. **Machines in code with no owning spec** (now given a data model,
   with no invariant): `MultipartState`, `ViewState` (the data model had
   only `StreamProcessorStatus`, which has no code counterpart).
   `NamespaceCreationState` (Creating is test-only), `RepairState` (no
   guard), `CircuitState` (test-only) and `KeyManagerStatus` (constant
   Healthy) have no spec and no live transitions; left unspecified.
7. **Raft groups.** `raft.md` lists audit shards as a Raft group; the
   server runs an in-memory audit log. It says the control plane holds
   tenants and node lifecycle; it holds neither. ADR-047 F-2's
   `idempotency_key` dedup index does not exist (dedup is a bounded
   `perspective_seq` window). ADR-007 lists a destroy-epoch step with no
   command and contradicts itself on snapshots (:42 vs :77). The key
   groups share one command type with no apply-time separation.
8. **AccessRequestStatus / FederationStatus.** `Expired` is never
   entered. The code's `PeerStatus` (Active/Unreachable/Syncing/
   Deregistered) does not match the data model's names.

None of these is fixed in Phase 24 (owner re-scope, 2026-12-16).
