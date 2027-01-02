# Release Notes

## 2027.60

The first release since 2026.43.931 of June 2026. Nearly everything that decides whether data is safe, or who may see it, was built or changed in between.

### Upgrade from 2026.43.931

**Nobody has tested one. Begin with empty disks, and copy the data over with a client.** The layout of stored data, the log of the keyservers and what the nodes say to each other have changed. Nothing goes back to the old version either.

From here on [Upgrades](../operate/upgrades.md) says how. Releases will say here whether they can be installed node by node.

### What is new

- **Identities and rights inside a tenant.** Tokens of your identity provider, one access list for each file and directory that counts for S3, NFS and FUSE alike, S3 access keys, and bucket policies that can only narrow. Who has no right can do nothing. [Identities and Rights](../secure/identities-and-rights.md)
- **Keys.** Keyservers of their own that hold the system key, a [key of the tenant's own](../secure/tenants-own-key.md) at an external provider, rotation and destruction of the system key, rotation of a tenant's key for what is stored from then on, and deleting a tenant by destroying its key. [Keys](../secure/keys.md)
- **Audit.** A replicated log of who did what, records of each read if a tenant wants them or has to have them, retention holds, and a receiver of the tenant's own. [Audit Records](../secure/audit.md)
- **Nodes, disks and shards.** Take out a node that is alive, or one that is dead with two administrators. Evacuate and remove disks. Shards split and merge by themselves. [Operate](../operate/nodes.md)
- **Limits and maintenance.** Quotas for capacity and rates, compression for each tenant, and a maintenance mode. [Maintenance and Limits](../operate/maintenance-and-limits.md)
- **A new web page for operators**, for browsers with the certificate of an administrator. It shows, and changes nothing. [Web page](../operate/dashboard.md)
- **Uploads in parts go through every node.** Before, all parts and the end of an upload had to go to the node that began it. [S3](../clients/s3.md#multipart-upload)
- **Clients.** A cache on the compute node that is encrypted, and filled before a job; decryption in the client, where two administrators allow it. [Client Cache](../clients/client-cache.md)
- **A proof.** What the cluster promises is derived from 52 rules in Lean. Each of the rules is built into the programs, and 161 proven functions run in them. [The Correctness Theorem](../architecture/theorem.md)

### What is different

- **`KISEKI_PROFILE` is `production` if you do not set it**, and refuses much that worked before: to run without TLS, without locked memory, with open admin routes. [What production refuses](settings.md#what-the-production-profile-refuses)
- Settings that cannot be read stop a node. Before, it went on without them.
- There is one administration tool, `kiseki-admin`, with certificates. `kiseki-storage`, the administration commands of `kiseki-server` and the HTTP routes that changed something are gone. So are `kiseki-client whoami`, `quota`, `topology` and `namespaces`. [Command Line](cli.md)
- The web page is no longer at port 9090 of a cluster with TLS: set `KISEKI_UI_ADDR`. The JSON of `/ui/api/` is at `/admin/`. [REST](rest.md)
- `/tmp` and `/var/tmp` are never chosen for data unless you tag them.

### Know before you use it

- **There is no backup, and no second site.** [What Kiseki does not have](../install/planning.md#what-kiseki-does-not-have)
- **Renew the certificate of a node or a keyserver with the same private key.** What they keep on disk is sealed with it. With a new key on all keyservers, all keys are lost. [Keyservers](../install/keyservers.md)
- **In a bucket or tenant with the tag for HIPAA nothing gives its space back for six years**, also not what is overwritten. Tag the documents, and not the scratch space.
- The servers and keyservers let no program of their own user read their memory. `gdb`, `strace` and `perf record -p` need root.
- The list of revoked certificates is read at the start only.
- The sealed link for Slingshot (CXI) was tested over TCP and has never run on CXI hardware.
