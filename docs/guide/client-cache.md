# Client Cache & Staging

> **Implementation reference (ist).** This page describes how the current build is run. What the
> system must guarantee is stated in `specs/` and the [architecture](../architecture/client-cache.md)
> pages; where this page disagrees with them, they win.

A FUSE mount can keep what it reads on a disk of the compute node, and read it from there the next
time (ADR-031 §12). That helps with data that is read again and does not fit into memory. What fits
into memory the kernel keeps already.

## A mount with a cache

```bash
kiseki-client mount \
    --endpoint kiseki://storage-1.example.org:9103 \
    --ca /etc/kiseki/ca.pem --cert /etc/kiseki/tenant.pem --key /etc/kiseki/tenant.key \
    --mountpoint /mnt/kiseki \
    --cache-dir /local-nvme/kiseki --cache-max 200GiB
```

| Option | Effect |
|---|---|
| `--cache-dir <directory>` | Turns the cache on. Without it nothing is kept on a disk |
| `--cache-mode <mode>` | `organic`: what is read is kept until there is no room. `pinned`: only what was staged, and staging is not built yet, so nothing. `bypass`: nothing. Default: `organic`, if the admins allow it |
| `--cache-max <bytes>` | At most so much for this mount, such as `200GiB`. The admins may allow less |

The directory has to be there. It and every directory above it must belong to the user of the mount
or to root, and nobody else may write to them, unless the sticky bit is set as on `/tmp`. No symbolic
link may be on the way to it: give the real path. Otherwise the mount does not start, and says so.

### What it may keep

The admins decide that with [`kiseki-admin cache`](../api/cli.md#cache), and the mount asks a storage
node every 30 seconds. Where nobody has set anything, a mount may keep 10 GiB, in the mode `organic`.
A larger `--cache-max` needs a cluster admin who raises the limit first.

Nothing is kept, whatever is set,

- of a bucket that is tagged HIPAA, or of a tenant that is;
- where the tenant has its reads recorded: one from the disk would leave no record;
- on a cluster of a single node, since it has no control plane that could say yes.

If the answer turns into a no, the mount removes what it has of the bucket, about 90 seconds after
the change at the latest. If no node can tell, it adds nothing, and serves what it has for 300
seconds. Other changes, such as another limit, count from the next mount.

### How fresh it is

- A program that opens a file sees every write that was finished before, as without a cache.
- A file that stays open shows a change of another machine after 5 seconds at most, plus the time by
  which a read of an object may be behind (5 seconds, unless the bucket has another preference).
- What the mount itself writes it sees at once. Writes go to the server and are not kept.
- Reads with `O_DIRECT` go to the server.

### What is on the disk

Each mount has a directory of its own, a *pool*, below `--cache-dir`. The files in it are sealed
with a key that is only in the memory of the mount. So they are worth nothing without it, also to
root, and also if the machine loses its power. The mount removes them when it ends, and when the
tenant's key is destroyed or not confirmed for too long.

- With a cache the process writes no core dump, and another program of the same user cannot read
  its memory. It locks its memory if it may, and warns otherwise: then a swap that is not encrypted
  can get the key. For a service, `LimitMEMLOCK=infinity` allows it.
- All pools below one directory take at most 80 % of its file system together, and nothing is
  written while less than 10 % of it is free.
- A part whose content does not match its checksum is not shown. The mount reads it from the server.

A mount that was killed leaves its files. The next one of the same user removes them. To remove
those of all users, run as root

```bash
kiseki-client cache --scrub /local-nvme/kiseki
```

for instance with a timer, which also covers a node on which nothing is mounted again:

```ini
# /etc/systemd/system/kiseki-cache-scrub.service
[Service]
Type=oneshot
ExecStart=/usr/local/bin/kiseki-client cache --scrub /local-nvme/kiseki

# /etc/systemd/system/kiseki-cache-scrub.timer
[Timer]
OnBootSec=0
OnUnitActiveSec=10min
[Install]
WantedBy=timers.target
```

Pools that are in use stay.

### What it fetches

A file is kept in parts of 1 MiB. A part is fetched whole if it is the first one of a file that is
read from its start, if the part before it was read last, or once more than half of it was asked for
within a minute. So a program that reads a few KiB here and there does not fetch much more than it
asks for, and little of what it reads is kept.

## Staging

Not built: `kiseki-client stage` **records intent only**, and nothing is fetched. `--dataset` writes
a list without content below `KISEKI_CACHE_DIR` (default `/tmp/kiseki-cache`), and `--status`,
`--release` and `--release-all` work on such lists. A mount does not look at them. What is planned is
in ADR-031 §12 (K10).

## Python and C

The Python and C libraries have an older cache of their own, which has nothing to do with the one
above: it neither asks for a policy nor seals its files. Nothing fills it, since the libraries do not
read from a cluster yet. See [Python SDK](python-sdk.md).
