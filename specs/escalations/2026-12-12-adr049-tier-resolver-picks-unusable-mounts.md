# Escalation: ADR-049 tier resolver selects mounts the server cannot use

**Status** (2027-01-02): **open.** Neither decision of ADR-049 rev 7 is built.

**Earlier status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **open for enforcement only** — the shipped defect was fixed in this file, and both design questions were decided in ADR-049 rev 7 (accepted 2026-12-15): Q2, tier paths must lie on persistent storage, is a clause (D) requirement; Q1, inventory and mark. Neither decision is built yet. Clauses: (D), Π.

**Date:** 2026-12-12
**From:** implementer (CI unblock for the enforcement-parity programme)
**To:** architect
**Method:** diagnosed from a BDD cluster-boot failure after adding child-liveness
detection to the acceptance harness
**Severity:** 1 shipped defect (fixed here) + 2 residual design questions (open)

## What happened

Every `@integration` BDD scenario that needs a real cluster failed to boot. The
node died during startup with:

```
ADR-049 first-boot local resolve: wrote pointer file using built-in default policy
ADR-049 boot using pointer-resolved tier paths (kiseki-tier-paths.json)
Creating database at /kiseki/small-object
server error: small object store at /kiseki/small-object:
  FjallError: Io(Os { code: 13, kind: PermissionDenied })
```

`PlacementPolicy::built_in_default()` orders the `SmallObject` tier's
preferences `Tag("fast-small")`, `Class(Nvme)`, `Class(Ssd)`, `DataDir`
(`kiseki-common/src/metadata.rs:398-403`). `discover_local_inventory` inventories
every real mount from `/proc/mounts` and classifies it by media type, so on any
host whose root filesystem is NVMe — every modern dev box, and the GitHub
runners — `/` matches `Class(Nvme)` and wins ahead of `DeviceMatcher::DataDir`.
The resolver therefore returns `/` as `chosen_mount` and the runtime opens fjall
at `<mount>/kiseki/small-object` = `/kiseki/small-object`.

Whether that works depends entirely on the uid:

| Lane | uid | Outcome |
|---|---|---|
| Python e2e via docker compose | 0 | `/kiseki` is creatable → **green** |
| BDD acceptance (dev box, CI runner) | non-root | `EACCES` → **node dies at boot** |

So the lane with the weakest isolation masked the defect, and the lane that
caught it was read as "flaky BDD". It is not flaky; it is deterministic.

## Fix applied

`crates/kiseki-server/src/cluster_control/device_discovery.rs` — discovery now
skips mounts the process cannot write to (`access(2)`, `W_OK | X_OK`), alongside
the existing "skip mounts reporting 0 total" filter. The data_dir fallback entry
is never filtered, because the resolver contract requires
`DeviceMatcher::DataDir` to always have a target.

This is a correctness fix, not a test accommodation. Every tier policy in
`built_in_default()` is `PolicyMode::BestEffort`, which already means an
unsuitable device must be passed over for the next preference — and a device the
server cannot write to is unsuitable. Root-run deployments are unaffected:
`access(2)` succeeds for uid 0, so docker compose keeps its current paths.

## Residual questions for the architect

**Q1 — should an unusable device be dropped from the inventory, or inventoried
and marked?** The fix drops it. That means the control-plane catalog
(`UpsertNodeInventory`) no longer sees devices that physically exist but are not
writable by this process, so an operator debugging a placement decision cannot
tell "device absent" from "device present but not ours". ADR-049 §D1 describes
discovery as reporting what is there. A `usable: bool` on `DeviceEntry`, with
the resolver filtering rather than discovery, would preserve both. That is a
catalog format change, hence this escalation rather than a unilateral fix.

**Q2 — root-run deployments write tier data outside the mounted volume.** This
is unchanged by the fix and is worth a decision on its own. In
`docker-compose.yml` the data volume is mounted at `/data` and
`KISEKI_DATA_DIR=/data`, but because the container runs as root the resolver
still selects `/` for `SmallObject`, so inline-object data lands at
`/kiseki/small-object` **inside the container's writable layer** — not on the
mounted volume. It does not survive container replacement. The e2e suite does
not catch this because it never restarts a container and expects inline data to
persist. Either the compose file should pin tier paths, or the resolver should
prefer `DataDir` over a media-class match on the root filesystem.

Q2 is the more serious of the two: Q1 is an observability gap, Q2 is silent
non-durability in the configuration we ship as the reference deployment.

## Cross-references

- ADR-049 §D1 (device discovery), §D8.1 (`kiseki-tier-paths.json` pointer file)
- `specs/implementation/enforcement-parity.md` — the programme this unblocked
- `crates/kiseki-server/src/cluster_control/{device_discovery,resolver,boot_paths}.rs`
