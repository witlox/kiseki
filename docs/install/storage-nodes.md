# Storage Nodes

This page installs three storage nodes, `node1` to `node3`, under the production profile and with certificates. Do steps 1 to 5 on
each node, and then step 6 on all of them together.

**You need:** [a plan](planning.md) of names, disks and ports, the [certificates](certificates.md) of the nodes, and the
[keyservers](keyservers.md) running.

## 1. The programs

From the archive `kiseki-server-<architecture>.tar.gz` of a [release](https://github.com/witlox/kiseki/releases), or
[built from source](../develop/build-and-test.md#build):

```bash
sudo install -m 0755 kiseki-admin /usr/local/bin/
# Its user may run it and not read it: then Linux lets no other program of that user look into it.
sudo install -o root -g root -m 0711 kiseki-server /usr/local/bin/
sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin kiseki
sudo install -d -m 0755 /etc/kiseki
sudo install -d -m 0750 -g kiseki /etc/kiseki/tls
```

## 2. The disks

Three file systems on redundant SSDs, mounted by `/etc/fstab` so that they are there before the service starts:

```bash
# after mounting:
sudo install -d -m 0700 -o kiseki -g kiseki /var/lib/kiseki       # the data directory
sudo install -d -m 0700 -o kiseki -g kiseki /srv/kiseki-meta      # metadata
sudo install -d -m 0700 -o kiseki -g kiseki /srv/kiseki-small     # small files
```

`KISEKI_DEVICE_TAGS` says which is which. Name them, and do not leave it to the program: without tags it takes any NVMe or SSD file system that
it can write to. If you have no extra disk, leave the variable and the two mounts out. Then all is in the data
directory, and the node warns of a [shared disk](planning.md#disks-of-a-storage-node).

For the data of files, whole disks by a name that does not change:

```bash
ls -l /dev/disk/by-id/
sudo wipefs /dev/disk/by-id/nvme-EXAMPLE_SERIAL_1      # shows what is on it, and changes nothing
```

The node puts its own format on a disk that is empty. It does not touch one that is mounted or has a file system, a partition table,
or a volume or RAID on it, and does not start then. `sudo wipefs -a <disk>` empties such a disk. **That destroys what is on it**: look twice.

Without `KISEKI_RAW_DEVICES` the data goes into one file in the data directory, of 4 GiB unless
`KISEKI_CHUNK_DEVICE_BYTES` says otherwise.

## 3. The certificates

On node1; on the others with their own files:

```bash
sudo install -m 0644 ca.pem /etc/kiseki/tls/ca.pem
sudo install -m 0644 node1.pem /etc/kiseki/tls/node.pem
sudo install -m 0640 -g kiseki node1.key /etc/kiseki/tls/node.key
```

## 4. The settings

Take [`examples/storage-node.env`](https://github.com/witlox/kiseki/blob/main/examples/storage-node.env) as `/etc/kiseki/storage-node.env`, mode
`0600`. What a cluster needs:

| Variable | Value |
|---|---|
| `KISEKI_NODE_ID` | `1`, `2`, `3`: another one on each node. Without it the node starts **as a cluster of its own**. |
| `KISEKI_BOOTSTRAP` | `true` on exactly one node, `false` on the others. It can stay like that. |
| `KISEKI_RAFT_PEERS` | `1=node1.example.com:9300,…`, the same on all nodes. Names, not addresses. |
| `KISEKI_RAFT_ADDR` | `0.0.0.0:9300` |
| `KISEKI_KEYSERVER_ADDRS` | `ks1.example.com:9400,…`, all keyservers |
| `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | the three files of step 3 |
| `KISEKI_DATA_DIR` | `/var/lib/kiseki`. **Without it everything is in memory, and lost when the process ends.** |
| `KISEKI_DEVICE_TAGS`, `KISEKI_RAW_DEVICES` | the disks of step 2 |
| `KISEKI_PORTMAP_ADDR` | `disabled`, as port 111 needs root |
| `KISEKI_ADMIN_TOKEN` | the output of `openssl rand -hex 32`, the same on all nodes. Without it the web pages and `/admin` answer 503. |

There is no `KISEKI_PROFILE`: that means production. It is recorded when the cluster starts for the first time, and a node
with another one does not start. All variables: [Settings](../reference/settings.md).

## 5. The service

Take [`examples/kiseki-server.service`](https://github.com/witlox/kiseki/blob/main/examples/kiseki-server.service) as
`/etc/systemd/system/kiseki-server.service`. If you chose other directories, name them all in `ReadWritePaths`.

`LimitMEMLOCK=infinity` has to stay: a production node that cannot lock the memory of its keys does not start.

## 6. Start

On **all three**, one right after the other:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now kiseki-server
```

The first start needs all nodes: the cluster begins when every node has said that it has nothing yet. Later a majority is enough.

## How you see that it works

```bash
for n in 1 2 3; do curl -s http://node$n.example.com:9090/health; echo; done      # OK, three times
```

`/health` says `OK` as soon as the node has its key from the keyservers, and `NOT READY` with status 503 until then. Next:

```bash
export KISEKI_ADMIN_TOKEN=…                                     # the one of step 4
kiseki-admin --endpoint http://node1.example.com:9090 status    # Nodes: 3/3, and no SHARED DISK
kiseki-admin --endpoint http://node1.example.com:9090 shards    # none yet; after the first bucket, every shard has a leader

kiseki-admin device list --control node1.example.com:9100 \
  --ca ca.pem --cert admin-alice.pem --key admin-alice.key      # the disks of node1
```

Then look, on each node, where small files and metadata are. This matters:

```bash
sudo cat /var/lib/kiseki/kiseki-tier-paths.json
```

Every path in it has to begin with one of **your** mounts, such as `/srv/kiseki-meta/kiseki/…`. If one begins with anything
that does not survive a restart, stop here: nothing is stored yet, so empty the data directory, correct `KISEKI_DEVICE_TAGS` and the unit, and
start again. Once there is data, moving is [more work](../operate/disks.md#move-metadata-or-small-files-to-another-disk).

## What can go wrong

`journalctl -u kiseki-server -b` has the reason. The program says what is wrong and ends.

| What you see | What to do |
|---|---|
| A variable is named | Correct it; [Settings](../reference/settings.md) has the form. |
| It is about its certificate and its voter | The URI in the certificate is not `spiffe://cluster/fabric/<host>` with the host of this node in `KISEKI_RAFT_PEERS`, or there are two. [Fields](certificates.md#what-is-in-each-certificate) |
| It is about a voter that is listed by its IP address | Use names in `KISEKI_RAFT_PEERS`. |
| It is about locking memory | `LimitMEMLOCK=infinity` in the unit |
| A disk is in use | Something is on it already: step 2. |
| `/health` stays at 503 | No key. Look at `KISEKI_KEYSERVER_ADDRS`, port 9400, the log of the keyservers, and the certificate of this node. |
| Nodes run, and a shard has no leader | One of the nodes has not started for the first time yet, or port 9300 is closed between them. |

More is in [Troubleshooting](../operate/troubleshooting.md#a-storage-node-does-not-start).

## A network of its own for administration

Administrators and keyservers use port 9100, which clients use too. The node says so with a warning at each start. To separate
them, give administration an address in another network, on **every** node, with the list of all nodes:

```
KISEKI_MGMT_ADDR=10.1.0.11:9110
KISEKI_MGMT_PEERS=1=node1-mgmt.example.com:9110,2=node2-mgmt.example.com:9110,3=node3-mgmt.example.com:9110
```

These names have to be in the certificates of the nodes as further DNS names. Use these addresses in
`KISEKI_KEYSERVER_AUDIT_ADDRS` and for `kiseki-admin --control` then. `KISEKI_METRICS_ADDR` can be set to an address of that network as well.

## In containers

`Dockerfile.server` in the repository builds an image with `kiseki-server`, `kiseki-keyserver` and `kiseki-admin`. Everything above
holds for it. In addition:

- The data directory and the mounts for metadata and small files are volumes. Never let them be in the container's own file system: it is gone with the container.
- The container needs the right to lock memory: `--ulimit memlock=-1`.
- The image runs as root. Look at `kiseki-tier-paths.json` as above.
- The compose files in the repository are for development. They use `KISEKI_PROFILE=dev`, and no protection.

Next: [First Tenant, Bucket and Rights](first-tenant.md).
