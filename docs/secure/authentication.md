# Authentication

Who may connect, and as whom. A cluster with TLS asks two things:

1. **Of which tenant, or with which office?** The certificate says it, or for S3 the access key.
2. **Who inside the tenant?** A token of the tenant's own identity provider says it, or a Kerberos
   ticket. Without one the request is `anyone` of the tenant.

What they then may do is set with [rights lists](identities-and-rights.md). How to make the
certificates is in [Certificates and roles](../install/certificates.md).

## Certificates and what each is good for

One certificate authority signs all of them: the cluster's. Whoever has it can make
themselves anything, so keep it off the cluster.

| Certificate of | What is in it | Good for |
|---|---|---|
| a storage node | URI `spiffe://cluster/fabric/<its name in KISEKI_RAFT_PEERS>` | talking to other nodes, getting keys from the keyservers |
| a keyserver | URI `spiffe://cluster/keyserver/<id>` | the group of the keyservers |
| a cluster admin | `OU=admin` and a name (CN), **no URI** | [`kiseki-admin`](../reference/cli.md): nodes, devices, shards, holds, system keys |
| somebody on call | `OU=sre-on-call` and a name | looking at devices, pools, shards, repairs and maintenance. Changes nothing |
| somebody who handles an incident | `OU=sre-incident-response` and a name | the same, and starting a scrub and a repair |
| a tenant's admin | URI `spiffe://kiseki/tenant/<tenant-id>`, `OU=tenant-admin`, a name | keys, rights, access keys, identity providers and records of their tenant; all of its data |
| a program that fetches a tenant's audit records | the same URI, `OU=audit-receiver`, a name | that, and nothing else |
| a tenant's workload | the same URI, no OU | the tenant's data, as far as the rights go |

- A certificate with two of these OUs is refused. So is one with two tenants' URIs.
- An OU has to be written exactly so. `Audit-Receiver` is good for nothing.
- The name (CN) of an admin is what the audit log shows. Give each person their own certificate.
- **Issue no certificate with `OU=audit-receiver` before every server is upgraded**: an older one takes it
  for a workload's.
- The cluster admin's certificate opens no tenant's data, settings or keys. To see a tenant's buckets or
  the record of an object they [ask the tenant](../reference/cli.md#access).

A server alone checks nobody else: there is no central service that has to answer before a request is served.

## What each port asks for

| Port | Certificate | Who it is in the tenant |
|---|---|---|
| S3 (9000) | optional. An [access key](../clients/s3.md#authentication) does as well | a [short-lived key](../clients/s3.md#keys-for-a-person-or-a-job) that was given for a token |
| NFS (2049) | of the first tenant, or [one made from a token](../clients/nfs.md#who-the-client-is) | that certificate, or a [Kerberos ticket](../clients/nfs.md#kerberos-each-user-of-a-machine) |
| mounts and native API (9100, 9103) | of a tenant | a token: a [mount's token file](../clients/fuse-mount.md#who-the-mount-is), `authorization: Bearer` over gRPC |
| advisory (9101, 9102) | of a tenant | – |
| management (`KISEKI_MGMT_ADDR`, or 9100) | of an admin, or a tenant's admin for its own settings | – |
| between nodes (Raft port, 9150) | of a storage node | – |
| keyservers (9400) | of a storage node, a keyserver, a cluster admin or a tenant's admin, each for its own commands | – |
| web page (`KISEKI_UI_ADDR`) | of a cluster admin or an SRE | – |
| admin HTTP (9090) | none, and **no TLS**. A token: `KISEKI_ADMIN_TOKEN` | – |

## Without TLS

A node with the `production` profile, which is the default, does not start without certificates. With
`KISEKI_PROFILE=dev` or `test` it does, and then **nobody is asked who they are**: every request over S3,
NFS and a mount runs as the cluster's first tenant, and everybody who reaches the management port is a
cluster admin. That is for one machine.

NFS has two switches of its own for running without TLS
([NFS](../clients/nfs.md#transport-security)). Leave them off.

## Revoking a certificate

Set `KISEKI_CRL_PATH` to the authority's revocation list (PEM) on every storage node and keyserver. A
revoked certificate then gets no new connection, on any port that has TLS.

- **The list is read once, when the server starts.** After you have put a new one in place, restart the
  servers, one at a time.
- Connections that are open stay open until then.
- Clients, `kiseki-admin` and mounts have no such list. They go on trusting a node whose certificate was
  revoked until it expires.
- A tenant's Vault needs the list too ([a tenant's own key](tenants-own-key.md)).

So give certificates a short life. Mounts take a new one before the old one ends; a server reads its own at the
start only, so restart it in time.

**Renew the certificate of a server with the private key that it has.** A keyserver's data is sealed with that key:
if all keyservers start with new ones, all data is lost. See
[a keyserver's private key](keys.md#a-keyservers-private-key).

## gRPC role-based authorization

| Service | Who may call it |
|---|---|
| `StorageAdminService` | a cluster admin; on-call and incident certificates for the commands named above |
| `ControlService` | each command asks for a cluster admin, or for the admin of the tenant that it is about. A cluster admin cannot answer their own access request |
| `AdminService` | a cluster admin |
| `GatewayDataService` | any certificate of a tenant, for that tenant's data. The tenant that a request names has to be the certificate's |
| `WorkflowAdvisoryService` | any certificate of a tenant, for workflows of that tenant |
| `ClusterChunkService`, and what nodes ask each other | a storage node |
| the keyservers' services | a storage node for keys; a cluster admin for rotation and break-glass; a tenant's admin to rotate or destroy its key |

The services are described in [gRPC services](../develop/grpc.md).

## SPIFFE

The names in the certificates have the form of SPIFFE ids, so a SPIRE server can issue them. Kiseki
reads certificates from files: it does not talk to a SPIRE agent, so something has to write them there. A URI
of another form is ignored.
