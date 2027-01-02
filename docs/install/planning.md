# Plan a Cluster

What to decide before you buy or install anything. Two of these decisions cannot be changed later:
the number of storage nodes, and the host names.

## What a cluster is made of

| Machine | Program | How many | What it holds |
|---|---|---|---|
| Storage node | `kiseki-server` | 3 or more | Files, names, the cluster's settings, the audit records. Answers S3, NFS, FUSE and the native clients. |
| Keyserver | `kiseki-keyserver` | 3 (an odd number) | The keys with which everything on the storage nodes is sealed. |
| Administrator's machine | `kiseki-admin` | any | Nothing. Issue the certificates on a machine that is not part of the cluster. |

Keyservers are small machines, but **a cluster without its keys has lost all its data**. So:

- Use three, on machines that do not share a disk, a power supply or a hypervisor.
- Do not put them on the storage nodes: whoever takes a storage node away would have data and keys.
- One keyserver works, and its disk is then the one disk on which everything depends.

## How many storage nodes

Redundancy follows from the number of nodes in `KISEKI_RAFT_PEERS`. It is not set anywhere else.

| Nodes | How files are stored | Raw space for 1 TB | A write is confirmed when | Nodes that can be lost once all copies or pieces are stored |
|---|---|---|---|---|
| 1 | one copy | 1 TB | it is on the node | 0 |
| 2 | two copies | 2 TB | it is on both | 1, but the cluster stops until it is back |
| 3–5 | three copies | 3 TB | it is on 2 nodes | 2 |
| 6 and more | six pieces, of which any four are enough (EC 4+2) | 1.5 TB | 4 pieces are stored | 2 |

Small files and all names are kept in groups of three voting nodes. They take writes as long as two of
the three are there. So with any number of nodes, plan for **one** node being away at a time.

**A production cluster cannot grow.** A node that is added to the list is refused by the nodes that are
there ([Nodes](../operate/nodes.md#adding-a-node)). It can shrink, but a node may leave for good
only if 3 others stay (in a cluster of 3 to 5) or 6 others (from 6 on):

| You want | Nodes |
|---|---|
| The smallest production cluster. A broken node has to be repaired or replaced under its old name | 3 |
| The same, and a node may be taken out for good | 4 |
| EC 4+2 | 6 |
| EC 4+2, and a node may be taken out for good | 7 |

## Names

Every storage node and keyserver needs a DNS name that all others can look up. Use the full name in
lower case, such as `node1.example.com`. Under the production profile a storage node that is listed by its
IP address is refused. The name is in the certificate and in the cluster's state: a node cannot be
renamed later. Changing its IP address is possible.

## Disks of a storage node

| For | Where | Redundant? |
|---|---|---|
| Operating system | its own disk | as you like |
| The data directory (`KISEKI_DATA_DIR`): logs of the shards, settings of the cluster | SSD or NVMe, a file system of its own | yes, RAID-1 |
| Metadata: names, sizes, where each piece lies | SSD or NVMe, another disk than the data directory | yes, RAID-1 |
| Small files | SSD or NVMe; may share the disk of the metadata | yes, RAID-1 |
| The data of files (`KISEKI_RAW_DEVICES`) | any number of whole disks, without a file system | **no RAID**: the cluster keeps copies on other nodes |

- Losing the data directory or the metadata costs the node everything it has: it has to be
  [started again empty](../operate/nodes.md#a-node-that-lost-its-disk). That is why they belong on RAID-1.
- If metadata or small files are on the disk of the system or of the data directory, the node starts, and
  says `!!! SHARED DISK !!!` in its log and in `kiseki-admin status` for as long as that lasts. It compares
  disks and not paths: two partitions of one disk count as shared. Disks that a hypervisor or a storage
  network cuts out of one are not seen as one; that is for you to know.
- Use SSD or NVMe for the data directory. Every write waits for its log there. On a rotating disk the node
  warns at each start.
- Give the nodes about the same space for data. The smallest one is full first.

## How much space for metadata

**Every node holds the names and the small files of the whole cluster.** More nodes do not
give more room for names. The smallest node sets the limit:

```
files that fit = (size of the data directory's file system × 0.5) ÷ 512 bytes
```

- 512 bytes per file is the estimate the program itself works with. It has not been measured with real data.
- 0.5 is the soft limit, `KISEKI_META_SOFT_LIMIT_PCT`. From there on the cluster stores hardly any small
  files next to the names, to save room.
- Example: 1 TB gives 1,000,000,000,000 × 0.5 ÷ 512, about 970 million files.
- Small files need their own size on top. The cluster decides for each shard up to which size a file counts
  as small, between 128 bytes and 64 KiB, by the room that is left.

The soft and hard limits look at the file system of the data directory only. Nobody watches the file systems
of metadata and small files if these are elsewhere: plan them at least as large, and set an
[alert](../operate/monitoring.md#alerts) on them.

`kiseki-admin metadata-capacity` prints an estimate for the cluster: that of the node with the least room,
because every node has the metadata of all files.

## Memory and processors

There are no measured minimum figures. What is known:

- Files that clients have written and not finished are in memory: a sixth of the machine's memory by default
  (`KISEKI_WRITE_MEMORY_MB`). One tenant can have half of that, and no file that is
  written over NFS or a mount can be larger. **Nor can it be 4 GiB or more**, on any node: with the default a node needs 48 GiB
  to take the largest. Larger files go in over S3, [in parts](../clients/s3.md).
- The production profile locks the memory that holds keys. The service needs the right to do so (`LimitMEMLOCK=infinity`).

## Network

Which program listens where, and who has to reach it. All numbers can be changed in
[Settings](../reference/settings.md#listeners).

| Port | On | What | Who connects | TLS |
|---|---|---|---|---|
| 9000 | storage nodes | S3 | clients | yes |
| 2049 | storage nodes | NFS | clients | yes |
| 2052 | storage nodes | NFS direct reads (pNFS) | NFS clients | yes |
| 9103 | storage nodes | native protocol, FUSE | clients | yes |
| 9100 | storage nodes | gRPC: data and administration | clients, administrators, storage nodes, keyservers | yes |
| 9101, 9102 | storage nodes | workflow hints | clients | yes |
| 9150 | storage nodes | pieces of files between nodes; always the port of 9100 plus 50, on all addresses | storage nodes only | yes |
| 9300 | storage nodes | Raft | storage nodes only | yes |
| 9443 | storage nodes | [web page](../operate/dashboard.md), if you set `KISEKI_UI_ADDR` to this port | administrators | TLS, certificate of an administrator |
| 9090 | storage nodes | metrics, `/admin`, `/health` | storage nodes, monitoring, administrators | **no: plain HTTP** |
| 111 | storage nodes | port lookup for NFSv3; needs root, switch it off if nobody uses NFSv3 | NFSv3 clients | no |
| 9400 | keyservers | keys | storage nodes, administrators, tenants' administrators | yes |
| 9401 | keyservers | Raft | keyservers only | yes |

- Close 9300, 9401 and 9150 to everybody but the machines named. They check certificates, but there is no
  reason to offer them.
- Port 9090 is not encrypted, and its token can be read on the way. Keep it on a network that only administrators
  and the nodes reach. The nodes read it from each other.
- Administration can have an address of its own, see
  [Storage nodes](storage-nodes.md#a-network-of-its-own-for-administration).
- Keep the clocks of all machines together (chrony or similar). Certificates have a date, and some
  administration is refused if the clocks differ by more than 20 seconds.

## What Kiseki does not have

Know this before you plan around it:

| Missing | What it means |
|---|---|
| Backup and restore | No program copies the data elsewhere. See [Backup](../operate/backup.md). |
| Adding a node to a production cluster | Begin with as many as you will need. |
| Sealing older data again under a new key of its tenant | A tenant's key can be rotated, and what was stored before stays under the earlier one. See [Keys](../secure/keys.md#rotation-of-a-tenants-key). |
| NFS for every tenant | NFS serves the cluster's first tenant, and its bucket `default`. All others use [S3](../clients/s3.md) or the [FUSE mount](../clients/fuse-mount.md). See [NFS](../clients/nfs.md). |
| Files of 4 GiB and more over NFS or a mount | They are refused (`EFBIG`), and on a small node also smaller ones. Write them over S3, in parts. To be built before the next release ([#725](https://github.com/witlox/kiseki/issues/725)). See [Memory for unstored writes](../reference/settings.md#memory-for-unstored-writes). |
| A second site, or federation between clusters | One cluster is one site. |
| RDMA (InfiniBand, RoCE, Slingshot) | There is code for it, and no program that is shipped uses it. All traffic is TCP. |
| GPU-direct reads | Data goes through the client's memory. |
| FIPS-validated cryptography in the normal build | You can [build it yourself](../develop/build-and-test.md#a-fips-build). It is [no claim of compliance](../secure/model.md#fips). |

Next: [Certificates and Roles](certificates.md).
