# Kiseki

Kiseki is a distributed storage system for HPC and AI workloads. It stores files and objects, encrypted, on a cluster of Linux machines with local disks,
and serves them over S3, NFS and a FUSE mount.

## Where to begin

| You want to | Read |
|---|---|
| look at it on your own machine | [Try It on One Machine](install/try-it.md) |
| set up a cluster | [Plan a Cluster](install/planning.md), and the pages after it in their order |
| store and read data on a cluster that is there | [S3](clients/s3.md), [FUSE Mount](clients/fuse-mount.md), [NFS](clients/nfs.md) |
| let people of your tenant in | [Identities and Rights in a Tenant](secure/identities-and-rights.md) |
| run a cluster | [Monitoring and Alerts](operate/monitoring.md), [Nodes](operate/nodes.md), [Troubleshooting](operate/troubleshooting.md) |
| know what it protects, and from whom | [Security Model](secure/model.md) |
| change it | [Build and Test](develop/build-and-test.md), [Architecture](architecture/overview.md) |

## How it works

- **Storage nodes** run `kiseki-server`. Each has all the services: S3, NFS, the API for mounts and programs, and a web page for the admins.
  A client can talk to any of them.
- **Content** is cut into chunks, encrypted, and stored on several nodes: [three copies or erasure coding](install/planning.md#how-many-storage-nodes),
  depending on how many nodes there are. Small objects are kept with the metadata.
- **Names and metadata** are entries of logs. Each log, a *shard*, is kept by three nodes that agree by Raft. A shard belongs to one tenant.
- **Keyservers** run `kiseki-keyserver` on machines of their own. They have the master key. A cluster that loses them has lost its data.
- **Tenants** are separate from each other: keys, names, limits and records. Inside a tenant, lists of rights say who may do what.
- **Clients** on compute nodes run `kiseki-client`. A mount can [keep what it reads](clients/client-cache.md) on a local disk.

What the system has to guarantee is stated once, in [The Correctness Theorem](architecture/theorem.md). Parts of it are
[proven by machine](architecture/formal-verification.md), and that page says which.

## The programs

| Program | For |
|---|---|
| `kiseki-server` | a storage node |
| `kiseki-keyserver` | a keyserver |
| `kiseki-admin` | the admins of the cluster and of tenants: [Command Line](reference/cli.md) |
| `kiseki-client` | compute nodes: mounts, staging, and single objects |

## What it does not have

No backup, no way to add a node to a production cluster, no files of 4 GiB or more over NFS or a mount (S3 takes them), NFS for one tenant only, no second site, no RDMA, no reads directly into a GPU, no FIPS-validated cryptography in
the normal build. What that means for you is in [Plan a Cluster](install/planning.md#what-kiseki-does-not-have). Also, a rotation of a tenant's key
[does not seal older data again](secure/keys.md#rotation-of-a-tenants-key), and the C and Python libraries [do not read or write objects](clients/python-and-c.md).
Nobody has [measured](performance/README.md) the present version on a cluster.

What is known to be broken is in [`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations).
