# ADR-049 storage migration runbook

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

How to move a fjall keyspace from one path to another when a node's
ADR-049 tier resolver picks a new path for a tier that already holds
data. ADR-049 phase 6 specifies a `kiseki-admin storage migrate`
command for this; **it does not exist**. The manual procedure below is
the only supported path.

## When you need this

The server resolves a path for four tiers —
`small_object`, `intent_store`, `composition_meta`, `chunk_meta` — and
records the result in `$KISEKI_DATA_DIR/kiseki-tier-paths.json`
(mode 0600, shape `{"paths": {"<tier>": "<path>", …}}`). The Raft log
is not relocated; it always stays under `$KISEKI_DATA_DIR/raft/`. On
the next boot, stores open at exactly the recorded path.

The resolved path changes when the inputs to the resolver change. With
the built-in default policy the preference order is a tagged device
(`Tag`), then an NVMe mount, then an SSD mount, then the data
directory, and discovery skips mounts the process cannot write to. So
the path moves when, for example:

- a writable NVMe or SSD mount appears, disappears, or changes
  permissions;
- `KISEKI_DEVICE_TAGS` changes;
- the server starts running as a different user (root passes the
  writability check on almost every mount).

There is **no operator command to change the placement policy**:
`kiseki-admin topology placement-policy set-store-prefs` and
`kiseki-admin topology node-inventory show`, named in earlier versions
of this page, do not exist, and `SetPlacementPolicy` has no operator
surface.

> **Warning — check where your data actually is.** On a root-run node
> the resolver can pick `/` (the container's writable layer, under
> Docker) ahead of `KISEKI_DATA_DIR`. ADR-049 rev 7 (tier paths must be
> on persistent storage) is specified, not built
> ([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md)).
> Read `kiseki-tier-paths.json` on every node before relying on any
> backup or migration.

If the resolved path differs from the recorded one **and the recorded
keyspace is non-empty**, the I-CP-Move guard (ADR-049 §D8.1) stops the
boot. `kiseki-server` exits with a single-line error:

```
ADR-049 I-CP-Move tripped on tier small_object: prior=/mnt/sata0/kiseki/small-object resolved=/mnt/nvme0/kiseki/small-object. Run `kiseki-admin storage migrate --tier=small_object --node=3` before retrying.
```

The command the message names does not exist. Use the manual procedure.

The re-resolve and the guard run in phase 5a, after the control-plane
Raft starts, which happens only on multi-node clusters. A single-node
deployment writes the pointer file on its first boot and keeps those
paths; it never trips I-CP-Move and never moves a tier.

## Option A: undo the inventory change

If the move was unintended (a new mount appeared, a permission
changed), the safest fix is to restore the previous inventory — unmount
the new device, make it unwritable to the `kiseki` user, or restore
`KISEKI_DEVICE_TAGS` — and start the server again. No data moves.

## Option B: manual migration

On the affected node:

```bash
set -euo pipefail

# 1. Stop kiseki-server so no fjall writes race the move.
sudo systemctl stop kiseki-server

# 2. Take PRIOR and RESOLVED from the I-CP-Move error. There is no
#    command that prints the resolved path; the error line is the only
#    source. The pointer file holds PRIOR.
journalctl -u kiseki-server -b -1 --no-pager | grep 'ADR-049 I-CP-Move tripped' | tail -1
TIER=small_object
PRIOR=$(sudo jq -er --arg t "$TIER" '.paths[$t]' "$KISEKI_DATA_DIR/kiseki-tier-paths.json")
RESOLVED=/mnt/nvme0/kiseki/small-object     # copy verbatim from `resolved=` in the error
echo "Migrating $TIER: $PRIOR -> $RESOLVED"
test -d "$PRIOR"                            # refuse to continue if PRIOR is missing

# 3. Make sure the destination's parent exists.
sudo mkdir -p "$(dirname "$RESOLVED")"

# 4. Copy the keyspace (a fjall database is a directory tree).
#    -a preserves perms + timestamps; --delete cleans stray files.
sudo rsync -a --delete "$PRIOR/" "$RESOLVED/"

# 5. Update the pointer file atomically (tmp + rename), mode 0600.
TMP=$(sudo mktemp "$KISEKI_DATA_DIR/kiseki-tier-paths.json.XXXXXX")
sudo jq --arg t "$TIER" --arg path "$RESOLVED" '.paths[$t] = $path' \
    "$KISEKI_DATA_DIR/kiseki-tier-paths.json" | sudo tee "$TMP" >/dev/null
sudo chmod 0600 "$TMP"
sudo chown "$(sudo stat -c '%U:%G' "$KISEKI_DATA_DIR/kiseki-tier-paths.json")" "$TMP"
sudo mv "$TMP" "$KISEKI_DATA_DIR/kiseki-tier-paths.json"

# 6. Restart kiseki-server. The pointer now equals the resolver output,
#    so I-CP-Move passes and the store opens at RESOLVED.
sudo systemctl start kiseki-server

# 7. Only after the checks in "Verify" pass, reclaim the old path:
#    sudo rm -rf "$PRIOR"
```

The guard reports one tier per boot. If more than one tier moved,
repeat the procedure for each tier the next boot reports.

## Verify

After the restart:

```bash
# I-CP-Move did NOT trip on this boot (expect no output).
journalctl -u kiseki-server -b --no-pager | grep "ADR-049 I-CP-Move tripped"

# Phase 5a completed and rewrote the pointer file.
journalctl -u kiseki-server -b --no-pager | grep "ADR-049 phase 5a boot"
# Expect: "ADR-049 phase 5a boot: catalog populated, pointer file saved".
# A "phase 5a boot non-fatal error (continuing)" line means the pointer
# was NOT rewritten — investigate before reclaiming PRIOR.

# The pointer file records RESOLVED for the tier.
sudo jq -r --arg t "$TIER" '.paths[$t]' "$KISEKI_DATA_DIR/kiseki-tier-paths.json"
```

## Cluster-wide rollout

For a 3+ node cluster, migrate one node at a time; only one node may be
down at a time on a 3-node cluster. Wait for each node to rejoin before
moving to the next.

No shipped endpoint reports that a restarted node has rejoined its
Raft groups and caught up: `/health` reports only that the node holds
its system master key (GH #109), and
`/cluster/info` has no node-state field. The check below is the
strongest available proxy — the node answers, and its view of the
shard map has a leader for every shard — and it **fails closed**: a
401, an empty body, an empty shard list or a timeout all stop the
rollout rather than pass it. `kiseki-admin` cannot be used here,
because it sends no bearer token.

```bash
set -euo pipefail
: "${KISEKI_ADMIN_TOKEN:?set KISEKI_ADMIN_TOKEN}"

wait_rejoined() {
    local host=$1 deadline=$((SECONDS + 600))
    until
        curl -fsS "http://${host}:9090/health" >/dev/null &&
        curl -fsS -H "Authorization: Bearer ${KISEKI_ADMIN_TOKEN}" \
            "http://${host}:9090/admin/topology/shards" |
            jq -e '(.shards | length) > 0 and all(.shards[]; .leader_id != null)' >/dev/null
    do
        if (( SECONDS > deadline )); then
            echo "${host}: not rejoined after 600 s — stopping rollout" >&2
            return 1
        fi
        sleep 5
    done
}

for NODE in 1 2 3; do
    ssh "kiseki-${NODE}" 'sudo systemctl stop kiseki-server'
    ssh "kiseki-${NODE}" 'bash /path/to/migrate-tier.sh'   # Option B, steps 2-6
    wait_rejoined "kiseki-${NODE}"
done
```

The shard map comes from the control plane's catalog and its leader
field is best-effort, so a pass shows that the cluster has leaders, not
that this node's replicas have caught up. Learner catch-up before
promotion (I-SF3) is not enforced either (B4 in
[`2026-12-11-proven-rules-not-enforced.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md)).
Leave time between nodes and check the node's log for Raft errors
before continuing.

## What if the migration is interrupted

If you stop after step 4 (copy done) but before step 5 (pointer
update), the pointer still names PRIOR, which is non-empty, so the next
boot trips I-CP-Move again. Recovery: re-run step 5, then start
`kiseki-server`.

If you stop after step 5 but before step 7 (cleanup), the next boot
succeeds (pointer matches resolved); the old path lingers as garbage
until you remove it.

Never edit the pointer file without copying the keyspace first: the
server would open an empty store at RESOLVED, and the data at PRIOR
would be silently orphaned.

## Specified, not built

ADR-049 phase 6 `kiseki-admin storage migrate --tier=<t> --node=<id>`:
quiesce writes to the tier on the node, drain pending group-commit
flushes (the `fsync_pending` hook chain, #212 — not ADR-046, which was
rejected), copy the keyspace with the store closed, atomically update
the pointer file, re-open the store at the new path, and resume writes —
without a restart.

## Related

- ADR-049 §D8 (operator-driven migration v1), §D8.1 (I-CP-Move
  enforcement), rev 7 (persistent tier paths — accepted, not built)
- `specs/features/device-inventory.feature` scenarios DI-4 and DI-4b
- `crates/kiseki-server/src/cluster_control/tier_paths.rs`
  (`save()` writes the pointer atomically; `compare_tier()` is the
  I-CP-Move check)
- `crates/kiseki-server/src/cluster_control/boot_paths.rs`
  (stores open at exactly the pointer path)
- `crates/kiseki-server/src/cluster_control/phase5_boot.rs`
  (calls `tier_paths::save` after a successful resolve)
