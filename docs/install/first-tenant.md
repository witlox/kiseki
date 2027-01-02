# First Tenant, Bucket and Rights

A tenant is a group of people and programs whose data is sealed with keys of its own. This page makes one, lets it make a bucket, and
stores an object.

Two people do this. In a small cluster it can be one person with two certificates.

| Who | Does | Certificate |
|---|---|---|
| The cluster's administrator | enters the tenant, issues its certificates | `OU=admin` |
| The tenant's administrator | says who may do what, makes access keys | `OU=tenant-admin` and the tenant's id |

The cluster's administrator cannot give themselves rights on a tenant's files: only the tenant's administrator sets those.

**You need:** a [running cluster](storage-nodes.md#how-you-see-that-it-works), the [CA](certificates.md) and the
certificate of a cluster administrator.

## 1. Enter the tenant

As the cluster's administrator:

```bash
export KISEKI_CONTROL=node1.example.com:9100,node2.example.com:9100,node3.example.com:9100
export KISEKI_ADMIN_CA=ca.pem

KISEKI_ADMIN_CERT=admin-alice.pem KISEKI_ADMIN_KEY=admin-alice.key \
  kiseki-admin tenant create-org "Acme Corp"
```

It prints the tenant's id and the URI for its certificates, `spiffe://kiseki/tenant/<id>`.

If a law applies to the data, say so now: `--tag hipaa`, `--tag gdpr` or `--tag revfadp`. **Tags cannot be taken back, and not be added
later** ([what they do](../secure/retention-and-shred.md#tags-of-a-law)).

## 2. Issue the tenant's certificates

With [`issue.sh`](certificates.md#2-a-command-that-issues-a-certificate), and the id from step 1:

```bash
id=…
sh issue.sh acme-admin "/CN=bob/OU=tenant-admin" 365 "clientAuth" "URI:spiffe://kiseki/tenant/$id"
sh issue.sh acme-mount "/CN=acme-mount"          365 "clientAuth" "URI:spiffe://kiseki/tenant/$id"
```

The second one is for mounts and programs; for S3 alone you do not need it. Give each person and each machine only their own files, and `ca.pem`.

## 3. Say who may make buckets, and who may use them

Until the tenant's administrator has said so, **nobody can do anything**. The shortest list that works gives every credential of the
tenant all rights but that of changing them. `open.txt`:

```
who-makes-buckets:
allow anyone add this
new-bucket:
allow anyone read,write,delete,list,add,pass this,files,directories
```

As the tenant's administrator:

```bash
export KISEKI_ADMIN_CERT=acme-admin.pem KISEKI_ADMIN_KEY=acme-admin.key
kiseki-admin rights set --tenant open.txt
kiseki-admin rights show --tenant
```

Nobody is told apart with this. To let some read and others write, people need identities:
[Identities and Rights](../secure/identities-and-rights.md). Do that before you store data that you want to keep, because each file keeps the
list with which it was made.

## 4. Make an access key

```bash
kiseki-admin access-key create
```

It prints the id and the secret. **The secret is not shown again.**

## 5. Make a bucket and store an object

```bash
export KEY=<access key id>:<secret access key>
S3=https://node1.example.com:9000

curl --fail --cacert ca.pem --user "$KEY" --aws-sigv4 aws:amz:us-east-1:s3 -X PUT $S3/datasets
curl --fail --cacert ca.pem --user "$KEY" --aws-sigv4 aws:amz:us-east-1:s3 \
     -X PUT --data-binary 'hello' $S3/datasets/hello.txt
curl --fail --cacert ca.pem --user "$KEY" --aws-sigv4 aws:amz:us-east-1:s3 $S3/datasets/hello.txt
```

The last command prints `hello`. Ask node2 as well: every node gives the same answer.

**Buckets cannot be deleted**, so choose the name with care.

## What can go wrong

| What you see | Why |
|---|---|
| `403 AccessDenied` at the first PUT | `who-makes-buckets:` of step 3 is missing. |
| `403 AccessDenied` at the second PUT | `new-bucket:` was missing when the bucket was made. Give the bucket its own list: `kiseki-admin rights set datasets <file>`. |
| `403 InvalidAccessKeyId`, `SignatureDoesNotMatch` | The id or the secret is not what step 4 printed. |
| `403 RequestTimeTooSkewed` | The clock of the client is wrong. |
| `503` | The node has no key from the keyservers, or a group of nodes has no majority. See [Troubleshooting](../operate/troubleshooting.md). |
| A certificate error of `kiseki-admin` | The name in `KISEKI_CONTROL` is not a DNS name in the node's certificate, or your certificate is not from this CA. |
| `kiseki-admin` says that you may not | The wrong one of the two certificates. |

## And then

| You want | Read |
|---|---|
| S3 tools and programs | [S3](../clients/s3.md) |
| A mount on Linux | [FUSE Mount](../clients/fuse-mount.md) |
| NFS. Only the first tenant of a cluster, `00000000-0000-0000-0000-000000000001`, can use it | [NFS](../clients/nfs.md) |
| A tenant that keeps its key in its own Vault. **Before it stores anything** | [A Tenant's Own Key](../secure/tenants-own-key.md) |
| Limits for a tenant | [Maintenance and Limits](../operate/maintenance-and-limits.md#quotas) |
| Alerts, before the cluster is used | [Monitoring and Alerts](../operate/monitoring.md#alerts) |
| To know what is not backed up | [Backup](../operate/backup.md) |
