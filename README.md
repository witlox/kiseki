<p align="center">
  <img src="logo.png" alt="kiseki" width="400">
</p>

<p align="center">
  <a href="https://github.com/witlox/kiseki/actions/workflows/ci.yml"><img src="https://github.com/witlox/kiseki/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/witlox/kiseki/actions/workflows/formal-verification.yml"><img src="https://github.com/witlox/kiseki/actions/workflows/formal-verification.yml/badge.svg" alt="Formal Verification"></a>
  <a href="https://codecov.io/gh/witlox/kiseki"><img src="https://codecov.io/gh/witlox/kiseki/branch/main/graph/badge.svg" alt="Coverage"></a>
  <a href="https://github.com/witlox/kiseki/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License"></a>
  <a href="https://github.com/witlox/kiseki"><img src="https://img.shields.io/badge/rust-stable-orange.svg" alt="Rust"></a>
  <a href="https://witlox.github.io/kiseki/"><img src="https://img.shields.io/badge/docs-mdbook-blue.svg" alt="Docs"></a>
</p>

---

Kiseki (軌跡, *trajectory*) is a distributed storage system for HPC and AI workloads. It stores files and objects, encrypted, on a cluster of
Linux machines with local disks, and serves them over S3, NFS and a FUSE mount.

It is young. Read [what it does not have](#what-it-does-not-have) before you plan
around it.

## What it does

| | |
|---|---|
| **S3** | buckets, objects, multipart uploads, access keys. [What works](docs/clients/s3.md) |
| **Mount** | `kiseki-client mount` shows a bucket as a directory, with locks and an identity for each mount. [More](docs/clients/fuse-mount.md) |
| **NFS** | NFSv3 and NFSv4.2, for the first tenant and one bucket of it. [More](docs/clients/nfs.md) |
| **Cache** | a mount can keep what it reads on a local disk of the compute node, and a data set can be fetched before a job. [More](docs/clients/client-cache.md) |
| **Redundancy** | three copies with 3 to 5 nodes, erasure coding 4+2 from 6 nodes on. What is missing after a failure is made anew |
| **Order** | names and metadata are in logs, each kept by three nodes that agree by Raft. Shards split and merge by themselves |
| **Encryption** | everything on the disks, with AES-256-GCM. The master key is on separate keyservers. A tenant can add a key in its own HashiCorp Vault, and can have all its data made unreadable by destroying its key. [More](docs/secure/keys.md) |
| **Connections** | TLS 1.3 with certificates on both sides between nodes and for mounts, and a key exchange that a quantum computer does not open later |
| **Tenants** | separate keys, separate names, limits for space and operations, and [lists of rights](docs/secure/identities-and-rights.md) for identities inside a tenant |
| **Records** | an [audit log](docs/secure/audit.md) on several nodes, for the cluster and for each tenant |
| **Proofs** | what the system must guarantee is [one theorem](docs/architecture/theorem.md), and parts of the design and of the code are proven in Lean 4. [What that means, and what not](docs/architecture/formal-verification.md) |

What the encryption protects from, and what not, is in the [security model](docs/secure/model.md). In short: from stolen disks, from the network and
from other tenants, **not from somebody who has taken over a running storage node**.

## What it does not have

- **Backup and restore.** Keep a copy of what matters [outside the cluster](docs/operate/backup.md).
- **Adding a node to a production cluster.** Begin with as many as you will need.
- A second site, or federation between clusters.
- InfiniBand, RoCE and Slingshot: there is code, but no program that we ship uses it. All traffic is TCP.
- Reads directly into the memory of a GPU.
- FIPS-validated cryptography in the normal build.
- **Files of 4 GiB and more over NFS or a mount.** [Write them over S3](docs/clients/fuse-mount.md#large-files), in parts.
- **NFS for more than one tenant**, or for another bucket than `default`. The others use S3 or a mount.
- Sealing older data again after a [rotation of a tenant's key](docs/secure/keys.md#rotation-of-a-tenants-key).
- Reading and writing from the C and Python libraries. Programs use a mount or S3.
- Measurements of the present version on a cluster. [The old ones](docs/performance/README.md)

## Try it

On one machine with Docker. **It asks nobody who they are and has no TLS for clients: not for a network, nor for data that you want to keep.**

```bash
git clone https://github.com/witlox/kiseki.git
cd kiseki
docker compose up --build --detach --wait

curl -X PUT http://localhost:9000/test-bucket
curl -X PUT --data-binary 'hello' http://localhost:9000/test-bucket/hello.txt
curl http://localhost:9000/test-bucket/hello.txt
```

The web page for operators is at <http://localhost:9090/ui>. [More about this](docs/install/try-it.md).

## Install a cluster

At least three storage nodes, and three small machines for the keys:

1. [Plan it](docs/install/planning.md)
2. [Certificates](docs/install/certificates.md)
3. [Keyservers](docs/install/keyservers.md)
4. [Storage nodes](docs/install/storage-nodes.md)
5. [The first tenant, its bucket and rights](docs/install/first-tenant.md)

The programs are in the [releases](https://github.com/witlox/kiseki/releases), for Linux on `x86_64` and `aarch64`, each with a file `.sha256`:

| Archive | Contents |
|---|---|
| `kiseki-server-<architecture>.tar.gz` | `kiseki-server`, `kiseki-keyserver`, `kiseki-admin` |
| `kiseki-client-<architecture>.tar.gz` | `kiseki-client`, the C library and its header |

## Documentation

At [witlox.github.io/kiseki](https://witlox.github.io/kiseki/), and in [`docs/`](docs/README.md):

| | |
|---|---|
| Connect clients | [S3](docs/clients/s3.md), [NFS](docs/clients/nfs.md), [FUSE mount](docs/clients/fuse-mount.md), [cache](docs/clients/client-cache.md), [Python and C](docs/clients/python-and-c.md) |
| Operate | [monitoring](docs/operate/monitoring.md), [nodes](docs/operate/nodes.md), [disks](docs/operate/disks.md), [upgrades](docs/operate/upgrades.md), [troubleshooting](docs/operate/troubleshooting.md) |
| Secure | [security model](docs/secure/model.md), [authentication](docs/secure/authentication.md), [keys](docs/secure/keys.md), [retention and deleting a tenant](docs/secure/retention-and-shred.md) |
| Look up | [settings](docs/reference/settings.md), [command line](docs/reference/cli.md), [REST](docs/reference/rest.md), [gRPC](docs/develop/grpc.md) |
| Understand | [architecture](docs/architecture/overview.md), [decisions](docs/decisions/index.md) |

## Develop

[Build and test](docs/develop/build-and-test.md) says what you need. `make` runs what has to pass before a commit. The specification
is in [`specs/`](specs/), and what is known to be broken in [`specs/escalations/`](specs/escalations/).

Kiseki is meant to work with [Lattice](https://github.com/witlox/lattice), which schedules jobs, and [Pact](https://github.com/witlox/pact), which configures nodes.

## License

Apache-2.0. See [LICENSE](LICENSE).
