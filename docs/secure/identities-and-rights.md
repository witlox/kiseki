# Identities and Rights in a Tenant

Who of your tenant may do what with your data. This page is for the tenant's admin. It takes you from
a tenant where nobody may do anything to one where each person and each job has the rights it needs.

**A bucket without a rights list is open to nobody**, not even with a good key. So this has to be done
once before the first write.

What you need:

- the certificate of the tenant's admin ([certificates](../install/certificates.md));
- a way to the storage nodes' management port (9100, or `KISEKI_MGMT_ADDR`);
- for named people and jobs: an OpenID Connect provider, such as Keycloak, and the name that its tokens
  have as audience.

Put the connection into the environment for what follows:

```bash
export KISEKI_CONTROL=node1:9100,node2:9100,node3:9100
export KISEKI_ADMIN_CA=ca.pem KISEKI_ADMIN_CERT=tenant-admin.pem KISEKI_ADMIN_KEY=tenant-admin.key
```

## Whom a list can name

| In a list | Is | Shown by |
|---|---|---|
| `anyone` | everybody with any credential of the tenant | an S3 access key, or the tenant's certificate |
| `every` | every identity of the tenant | a token, a short-lived S3 key, an NFS certificate made from a token, or a Kerberos ticket |
| `identity:ISSUER#SUBJECT` | one person or job | the same |
| `group:ISSUER#NAME` | a group of the provider | the same, but **not a Kerberos ticket** |

A request without an identity gets only what the list allows `anyone`, and **everything that a list denies to
somebody, whomever, is denied to it**. In the same way, what is denied to any group is denied to everybody who comes with a
Kerberos ticket, as a ticket does not say who is in which group.

## The quick way: everybody of the tenant alike

Good for one team with one key. Write a file `open.txt`:

```
allow anyone read,write,delete,list,add,pass this,files,directories
```

```bash
kiseki-admin rights set datasets open.txt
kiseki-admin rights show datasets
```

Nobody is told apart then: the records say which key was used, and not by whom.

## With identities

**1. Enter the provider.** This machine fetches its public keys over HTTPS:

```bash
kiseki-admin identity-provider set https://idp.example.org/realms/lab \
    --audience kiseki --groups-claim groups --fetch-keys
kiseki-admin identity-provider list
```

The issuer is written exactly as the tokens have it in `iss`. If the provider serves more people than yours, add
`--require CLAIM=VALUE`, or `every` means all of them.

When the provider changes its keys, run `kiseki-admin identity-provider sync <issuer>`. The cluster does it by
itself for hosts that its operator permits ([`KISEKI_IDP_FETCH_HOSTS`](../reference/settings.md#identity-providers)).

**2. Say who may make buckets, and what a new one gets.** `tenant.txt`:

```
who-makes-buckets:
allow group:https://idp.example.org/realms/lab#leads add this
new-bucket:
allow every read,list,pass this,files,directories
```

```bash
kiseki-admin rights set --tenant tenant.txt
```

Whoever makes a bucket with an identity gets an entry of their own in its list. With an access key there is no such
entry, so say under `new-bucket:` who may use it.

Without these settings nobody can make a bucket over S3. Then a cluster admin makes it
(`kiseki-admin topology namespace-create <name> --tenant <tenant-id>`), or the tenant's admin with
[`kiseki-admin bucket make`](../reference/cli.md#shards--forwarding), once a cluster admin has allowed it.

**3. Give a bucket its list.** `trials.txt`:

```
deny group:https://idp.example.org/realms/lab#interns delete this,files,directories
allow group:https://idp.example.org/realms/lab#trials all this,files,directories
allow every read,list,pass this,files,directories
```

```bash
kiseki-admin rights set trials trials.txt
```

The first line that is for whoever asks, and names the right, decides. If none does, the answer is no.

| Right | Allows |
|---|---|
| `read`, `write` | reading and changing the content of a file |
| `delete` | removing it |
| `list` | seeing what is in a directory |
| `add` | making something in it |
| `pass` | going through it to what is below |
| `rights` | changing the list, and the bucket's policy |

`this` is the bucket itself, `files` and `directories` what is made in it from now on.

**4. Let people show who they are:** a [token file for a mount](../clients/fuse-mount.md#who-the-mount-is),
[short-lived keys for S3](../clients/s3.md#keys-for-a-person-or-a-job), and for NFS
[a certificate made from a token](../clients/nfs.md#who-the-client-is) or
[Kerberos](../clients/nfs.md#kerberos-each-user-of-a-machine).

## How you see that it works

- `kiseki-admin rights show <bucket>` prints the list that counts. Every node goes by it within a minute.
- Try it as somebody: `kiseki-client rights show <path>` with their token shows the list, the mode, the owner and the group
  of a file.
- Refusals are in the [operation records](audit.md), with who it was: `kiseki-admin operation-records read <from>`.

## What you should know

- **Each file and directory has a list of its own**, made from that of the directory in which it was made. If you change
  the bucket's list later, what is there keeps its own. `kiseki-client rights apply` hands a directory's list down, and
  opens what somebody below had closed on purpose. So do not try lists out in a bucket that you want to keep.
- A file belongs to whoever made it, if they have an identity: its list has an entry for them.
- `chmod` on a mount or over NFS changes the same list. See [modes and owners](../clients/fuse-mount.md#modes-and-owners).
- **A bucket policy only narrows what the list gives.** That differs from AWS, where a policy can also give rights. One
  that was written for AWS may let fewer people in.
- **What was stored under `KISEKI_PROFILE=dev` stays open to `anyone`**, also after the profile has changed. Do not keep
  it.
- A server of a single node keeps no lists: there everybody of a tenant may do everything.
- The tenant's admin can always read and change everything in the tenant.

## Somebody leaves, or a credential is stolen

| What | Do this | It counts |
|---|---|---|
| Somebody leaves | Remove them at the provider, then `kiseki-admin identity-provider end-sessions <issuer>`. Everybody gets a new token then | within 60 s |
| A token was stolen | the same | within 60 s |
| The provider's signing key was stolen | `kiseki-admin identity-provider remove-key <issuer> <key id>` | within 60 s |
| An S3 access key was stolen | `kiseki-admin access-key revoke <id>` | within 60 s |
| The tenant's certificate was stolen | [Revoke it](authentication.md#revoking-a-certificate). That needs the cluster's operator, and a restart of the servers | after the restart |

One identity alone cannot be shut out by a command. To do it at once, put a line
`deny identity:ISSUER#SUBJECT all this,files,directories` first into the lists that matter. Note that it shuts out
everybody without an identity too, and that files that are there keep their own lists.

All options are in the [command line reference](../reference/cli.md#identity-provider), and how it was decided in
[ADR-059](../decisions/adr/059-identities-and-rights-inside-a-tenant.md).
