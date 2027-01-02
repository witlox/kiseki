# Disks and Pools

How to add, replace and take out disks, what happens when one is full, and where metadata and small files are.

The connection of `kiseki-admin` comes from the environment, as in [Nodes](nodes.md). Every command on this page is about **the one node** after `--control`. For the whole cluster, ask each node.

## See them

```bash
kiseki-admin device list --control node1.example.com:9100
kiseki-admin device show <device-id> --control node1.example.com:9100
kiseki-admin pool list --control node1.example.com:9100
kiseki-admin capacity                         # the whole cluster, over HTTP
kiseki-admin metadata-capacity                # the disks of the data directories
```

A device is a disk of `KISEKI_RAW_DEVICES`, or the file `data.dev` if there is none.

## Add a disk

1. Look up its name below `/dev/disk/by-id`. A name such as `/dev/nvme1n1` can be another disk after the next start.
2. Add it to `KISEKI_RAW_DEVICES`. The order does not matter.
3. Restart the node, and [wait for it](nodes.md#has-it-caught-up) before you do the next.

The node formats a disk that is empty. It does not start with one that is mounted, is one path of a multipath device, or has a file system, a partition table, a volume or a part of a RAID on it. Is it really free? `sudo wipefs -a <disk>` empties it, **and destroys what is on it**.

What is stored already stays where it is. Nothing is spread anew.

## Take a disk out

Also for a disk that is dead or going to be. **Do not just pull it.**

```bash
kiseki-admin device evacuate <device-id> --control node1.example.com:9100
kiseki-admin device show     <device-id> --control node1.example.com:9100
kiseki-admin device remove   <device-id> --control node1.example.com:9100
```

1. `evacuate`: the disk takes nothing new, and what is on it is copied to the node's other disks of the same kind. It is refused if they have no room for it, or while another disk of the node is evacuated. Add a disk then, or [drain the node](nodes.md#take-a-node-out).
2. `show` says how far it is, and why it waits if it does. It goes on after a restart. `--throughput <MB/s>` holds only until then; after that `rebalance_rate_mb_s` does ([Tuning](tuning.md)).
3. When its state is `removed`, `remove` answers with the path and the serial number of the disk, what else is on it, and whether it can be pulled. Until then it is refused.
4. Take the path out of `KISEKI_RAW_DEVICES` before the node starts again. **Never leave out the last one**: without the variable the node stores into a file in the data directory. Put a new, empty disk in its place.

`kiseki-admin device cancel <device-id>` ends an evacuation.

A dead disk is shown as `failed`. Evacuate it too: what was on it comes from other nodes. The node also starts when a dead disk is left out of `KISEKI_RAW_DEVICES`. `device show` counts what is still to do:

| Count | Meaning |
|---|---|
| `waits_for_repair` | could not be read, and comes from other nodes |
| `lost` | **no node that answers has it** |
| `held` | nothing uses it, but a retention hold keeps it |
| `not_asked_for` | no object uses it, but an upload may still ask for it. It goes after a day |

As long as one of them is above 0 the disk is not given up.

Nothing reads the SMART values of a disk. Watch them with your own tools.

## When disks are full

A write is refused when there is no room for it, and not before: S3 answers 507, a mount "No space left on device". Deleting frees space after
`KISEKI_CHUNK_RECLAIM_GRACE_S` (5 minutes), and not under a [retention hold](../secure/retention-and-shred.md).

`kiseki-admin pool status` calls a pool `warning` from 70 %, `critical` from 85 % and `readonly` from 95 %. **These are names only**: nothing stops or moves data because of them, and they cannot be changed. SSDs get slow when they are nearly full, so add disks at `warning`.

The data directory is another matter: see [metadata](../install/planning.md#how-much-space-for-metadata). If it is full the node cannot write its logs.

## Pools

A pool is a group of a node's disks of one kind. Normally you need none of this.

```bash
kiseki-admin pool create fast-nvme --device-class nvme --durability erasure_coding --ec-data 4 --ec-parity 2 \
  --control node1.example.com:9100
kiseki-admin pool create bulk --device-class hdd --durability replication --replication-copies 3 \
  --control node1.example.com:9100
kiseki-admin pool set-durability bulk --durability erasure_coding --ec-data 4 --ec-parity 2 \
  --control node1.example.com:9100
```

`set-durability` works for an empty pool only. Data that is there cannot be stored in another way, and no command spreads it anew.

## Where metadata and small files are

A node has four stores beside its logs: `small_object` (small files), `intent_store` (records of confirmed writes), `composition_meta` (names and sizes) and `chunk_meta` (where each piece lies). At the first start it chooses a place for each and writes that into `kiseki-tier-paths.json` in the data directory. From then on they are opened there.

It takes the first that exists:

1. a mount with the tag `fast-small` (for small files) or `fast-meta` (for the other three) in `KISEKI_DEVICE_TAGS`;
2. an NVMe file system that it can write to, and then an SSD one;
3. the data directory.

**Name them with tags**, so that nothing is left to 2. Without tags a node that runs as `root` can take `/`. **In a container `/` may be gone with the container**, and the data with it. Look at the file on every node:

```bash
sudo cat /var/lib/kiseki/kiseki-tier-paths.json
```

A disk with the file system right on it (`/dev/nvme0n1` without partitions), a RAID (`/dev/md0`) and LVM volumes are not recognized as NVMe or SSD. They need a tag.

If one of the stores is on the disk of the system or of the data directory, `kiseki-admin status` says [`SHARED DISK`](../install/planning.md#disks-of-a-storage-node), and `kiseki_node_shared_disk{store}` is 1.

## A node does not start because a place has changed

In a cluster a node looks at each start whether it would choose the same places again. If not, and the old store has data, it ends:

```
the store for small_object has data at /mnt/a/kiseki/small-object, and the settings say /mnt/b/kiseki/small-object. Nothing was changed. …
```

Nothing is lost. Something has changed: a mount is there that was not, or is missing, `KISEKI_DEVICE_TAGS` is another, or the service runs as another user.

- **You did not want that** (the usual case): bring back what has changed, and start the node again. No data moves.
- **You did**: move the store, as follows.

## Move metadata or small files to another disk

There is no command for it. On one node at a time, with the node stopped:

> **Never change the file without having copied the store.** The node would open an empty one, and what is in the old one would be missing, without any error.

1. Mount the new disk, give its directory to the user `kiseki`, and add it to `ReadWritePaths` in the unit.
2. Set the new tag in `KISEKI_DEVICE_TAGS`, and take it from the old mount.
3. `sudo systemctl stop kiseki-server`
4. Copy, and then change the file. The new path is always `<mount>/kiseki/` and the name of the store: `small-object`, `intent-store`, `composition-meta` or `chunk-meta`.

```bash
set -eu
STORE=small_object
NEW=/srv/kiseki-small/kiseki/small-object
FILE=/var/lib/kiseki/kiseki-tier-paths.json

OLD=$(sudo jq -er --arg s "$STORE" '.paths[$s]' "$FILE")
sudo test -d "$OLD"
sudo install -d -o kiseki -g kiseki "$(dirname "$NEW")"
sudo rsync -a --delete "$OLD/" "$NEW/"

sudo cp -a "$FILE" "$FILE.new"                                    # keeps owner and mode
sudo jq --arg s "$STORE" --arg p "$NEW" '.paths[$s] = $p' "$FILE" | sudo tee "$FILE.new" >/dev/null
sudo mv "$FILE.new" "$FILE"
```

5. Do that for each store that moves, and start the node. The error names one store at a time.
6. Look: no `I-CP-Move` in `journalctl -u kiseki-server -b`, and `pointer file saved` is there. Then [wait until the node has caught up](nodes.md#has-it-caught-up).
7. Only now remove the old directory, and go to the next node.

If you were interrupted after the copy and before the change of the file, the node ends with the same error: do the rest. A cluster of one node does not look whether places have changed. It opens what the file says, so the same steps work there.

More: [ADR-049](../decisions/adr/049-cluster-device-inventory-and-metadata-placement.md), [ADR-050](../decisions/adr/050-device-lifecycle-state-and-safe-removal.md).
