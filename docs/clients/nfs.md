# NFS

A storage node serves NFSv3 and NFSv4.2 on port 2049 (`KISEKI_NFS_ADDR`). For one tenant and
one bucket only:

- **NFS belongs to the cluster's first tenant**, whose id is
  `00000000-0000-0000-0000-000000000001`. A certificate that names another tenant is refused at
  the handshake. Other tenants use [S3](s3.md) or the [FUSE mount](fuse-mount.md).
- **It shows the bucket `default`** of that tenant, and no other.

| | |
|---|---|
| NFSv4.2 | sessions, open and close, byte-range locks, pNFS layouts for reading |
| NFSv3 | with MOUNT, and a small portmapper on port 111; no locks (mount with `nolock`) |

NFS is tested with the bytes that Linux sends, and the end-to-end tests mount with a Linux
kernel without TLS. **A mount with TLS (`xprtsec=mtls`) or Kerberos was not tried with a real
Linux client.** Try yours before you rely on it.

## How data is stored

What a client writes is collected in the gateway's memory and stored as one new object
when the client sends `COMMIT` (`fsync(2)`) or `CLOSE`, or asks for a stable
write (`O_SYNC`). Until then the gateway answers `UNSTABLE`, and the client
keeps its copy. The answer carries a verifier that changes when the gateway
starts again or drops data it could not store, which tells the client to send
uncommitted data once more. If the file was removed or renamed on another
gateway in the meantime, `COMMIT` answers `ESTALE` and nothing is stored. If
another file has the name by then, it is overwritten.

## Transport security

A server needs its certificate for NFS. Without one (`KISEKI_CA_PATH`, `KISEKI_CERT_PATH`,
`KISEKI_KEY_PATH`) it **does not start**, unless both `KISEKI_ALLOW_PLAINTEXT_NFS=true` and
`KISEKI_INSECURE_NFS=true` are set. That is for development: then anybody who reaches the
port has all files, the audit log gets a `SecurityDowngradeEnabled` at each start, and pNFS
layouts last half as long.

With a TLS bundle, a client either begins with the TLS handshake or asks for it
as RFC 9289 has it, which is what Linux does with `xprtsec=mtls`. The client
needs a certificate: one that says [who it is](#who-the-client-is), or one of the
cluster's CA. `xprtsec=tls` shows none, so the server
ends the handshake. Before the handshake the server answers only what `mount`
needs: whether there is TLS, which versions there are, and, for NFSv3, the
handle of the export's root. Everything else is refused (`AUTH_TOOWEAK`).

Linux sends the MOUNT protocol of NFSv3 in the clear, whatever `xprtsec` says.
Somebody on the path could give the client another handle there. NFSv4 has no
such step.

## Mounting

You need a certificate on the client ([who the client is](#who-the-client-is)), a running
`tlshd`, and [rights](#rights) on the bucket `default`.

```bash
# NFSv4.2
mount -t nfs -o vers=4.2,proto=tcp,xprtsec=mtls <node>:/default /mnt/kiseki

# NFSv3. Name the ports if the server's portmapper (KISEKI_PORTMAP_ADDR,
# port 111) is off or could not start:
mount -t nfs -o vers=3,nolock,proto=tcp,port=2049,mountport=2049,xprtsec=mtls <node>:/default /mnt/kiseki
```

With `xprtsec=mtls`, `tlshd` (of `ktls-utils`) must run on the client and know the client's
certificate and key, and the cluster's CA.

For pNFS over TLS, the certificate of each storage node must name the node's **address**
(`iPAddress`), because Linux checks a data server by that. A node that lacks it warns when it
starts, and clients then read through the node that they mounted.

Each machine needs a host name of its own. NFSv4 tells clients apart by it, and if two that show
no identity have the same, each ends what the other has open and locked. Where names repeat (images,
containers), set the module option `nfs.nfs4_unique_id`.

On one machine, with a [development server](../install/try-it.md) without TLS:

```bash
mount -t nfs -o vers=4.2,proto=tcp,port=2049 127.0.0.1:/default /mnt/kiseki
```

## Rights

A bucket is closed until its tenant's admin sets rights
([identities and rights](../secure/identities-and-rights.md)), also `default`, which is what NFS shows. The user
and group numbers that a client sends are not believed: anybody can send any. Who a client is, its
certificate says. One without that has only what the lists give `anyone`, and everything that they
deny to somebody is denied to it. For example, for everybody of the tenant:

```
allow anyone pass,list,add,delete this,directories
allow anyone read,write,delete files
```

The development setups (a single node, or `KISEKI_PROFILE=dev` without TLS) need no list.

### Who the client is

A client says who it is with a certificate that it makes from a token of the tenant's own identity
provider ([which the tenant's admin enters](../secure/identities-and-rights.md)):

```bash
kiseki-client nfs-certificate --endpoint kiseki://<node>:<port> \
    --ca ca.pem --cert tenant.pem --key tenant.key \
    --token-file /run/kiseki/token --out /etc/kiseki --renew
```

- `--cert` and `--key` are the tenant's certificate, as for `mount`. The new certificate is
  `/etc/kiseki/nfs.crt`, and its key `/etc/kiseki/nfs.key`. The key is made once, never leaves the
  machine, and without it the certificate is of no use to anybody. The directory has to be there, and to
  be writable for nobody else. To change the key, remove both files: also a program that runs with
  `--renew` makes new ones then.
- `/etc/kiseki/nfs.who` says for whom the certificate is. A token of somebody else is refused, because a
  mount goes on, with what it has read, as whomever the certificate names. To change the identity of a
  machine, unmount, remove that file, and start the program again.
- It holds for one hour, or for `--seconds` (900 to 43200), and never longer than the token. With
  `--renew` the program stays and makes a new one when a third of the time is left. Something else has
  to renew the token in the file.
- In the configuration of `tlshd` (`/etc/tlshd/config`; older versions read `/etc/tlshd.conf`, which wins if
  both are there):

  ```ini
  [authenticate.client]
  x509.truststore = /etc/kiseki/ca.pem
  x509.certificate = /etc/kiseki/nfs.crt
  x509.private_key = /etc/kiseki/nfs.key
  ```

  The server's certificate has to have the name or the address that the `mount` command uses.

**This is one identity for the whole machine.** `tlshd` shows the same certificate for every mount, and
everybody who reaches the mount acts as that identity. It suits a machine of one job or one service. On
a machine that several people share, use [Kerberos](#kerberos-each-user-of-a-machine), or the
[FUSE mount](fuse-mount.md), which has an identity for each mount.

When the certificate is over and there is no new one, or the tenant's admin has ended the provider's
sessions, the server ends the connection. The mount then waits, as for a server that is away (with `soft`
it gives errors). Linux connects again by itself, and goes on once there is a new certificate. The
server's log says that a client is not served, and why.

One certificate cannot be withdrawn alone. To shut out a machine, the tenant's admin ends all sessions
of the provider (`kiseki-admin identity-provider end-sessions`), and the others get new certificates.

### Kerberos: each user of a machine

With Kerberos each user of a machine is themselves over one mount. It comes on top of TLS: the machine's
certificate says of which tenant it is, and a user's ticket says who asks. It needs a cluster with TLS.

> **Not tried with a real Linux client yet.** The tickets were tried with MIT Kerberos, and the protocol with
> clients of our own that do what the source of Linux and of `rpc.gssd` does. Active Directory was not tried, and
> is not supported until it was. Try it with a few users first.

**1. The tenant's admin connects the realm with the identity provider.** Both have to know the same people:

```bash
kiseki-admin identity-provider set https://login.example --audience kiseki \
    --realm EXAMPLE.ORG
```

A ticket of `alice@EXAMPLE.ORG` and a token whose subject is `alice` are now one person, with the same files over
every protocol. Where the provider's `sub` is something else, name the claim that has the name of the principal
(`--subject-claim`). See [`identity-provider`](../reference/cli.md#identity-provider) for what these options mean and how
they can go wrong.

**2. The KDC's admin makes a principal for each name by which clients mount**, and one for each address or
name by which clients reach a data server of pNFS, and puts their keys in a file. The tenant's admin enters it:

```bash
kadmin -q "addprinc -randkey -e aes256-cts-hmac-sha384-192 nfs/files.example.org"
kadmin -q "ktadd -k kiseki.keytab -e aes256-cts-hmac-sha384-192 nfs/files.example.org"
kiseki-admin identity-provider keytab https://login.example kiseki.keytab
```

Then delete the file: whoever has it can act as everybody of the realm at this tenant. Up to a minute can pass
until every node knows the new keys.

**3. Each client machine** runs `rpc.gssd` (of `nfs-utils`) and `tlshd`, has the tenant's certificate in the
configuration of `tlshd` ([above](#who-the-client-is), with `tenant.pem` and `tenant.key`), and a keytab
of its own (`host/<machine>` in `/etc/krb5.keytab`):

```bash
mount -t nfs -o vers=4.2,proto=tcp,xprtsec=mtls,sec=krb5 files.example.org:/default /mnt/kiseki
```

Each user logs in (`kinit`), and is then who the ticket names. `krb5`, `krb5i` and `krb5p` are all taken. TLS
already seals the connection, so `krb5` is enough; the others sign or seal each call once more.

What to know:

- **Nobody's groups are known from a ticket.** What a list allows a group is not for who comes with one, and
  **what it denies to any group shuts all of them out**, the machines too. `chmod` makes such an entry if the group
  gets less than everybody. `kiseki-admin rights set` says so when it stores one.
- *Every principal of the realm is an identity of the tenant*, machines and services too, and an entry for `every`
  identity is for them.
- A machine without a keytab makes the state of the mount without an identity, and shares what all such machines may
  have open. Its users are still themselves.
- **Keep the ticket renewed while you hold a lock.** A lock gives way 90 seconds after the owner's last ticket
  ended, if somebody else wants it, and what is then written under it fails.
- A mount that is taken away while files are open whose users have no ticket any more can take some seconds longer.
- `kiseki-admin identity-provider end-sessions` also ends every login at the KDC before that moment: `kinit` again.
- If a ticket is refused, the server's log says why, and not who it was. `rpc.gssd` then gets a new ticket. Some
  builds do not (those without `rpc_gss_seccreate` of `libtirpc`) and have to be started anew, for example
  after a key was taken away.
- A certificate that was made from a token and a ticket have to name the same person, or the call is refused. So for
  a machine of several users give `tlshd` the tenant's certificate and not one from `nfs-certificate`.
- Mount a node by its own name. Behind a balancer that spreads one client's connections over nodes it does not work.
- Over NFSv3 a user's own files are shown as `nobody`'s. Use NFSv4.

## What works

| Operation | NFSv4 | NFSv3 |
|-----------|-------|-------|
| `open`, `close`, `read`, `write` | Yes. Stored on `COMMIT`, `CLOSE` or a stable WRITE. A file can be up to 4 GiB − 1 | Yes. Stored on `COMMIT` or a stable WRITE. The same limit |
| `create`, `unlink`, `mkdir`, `rmdir` | Yes | Yes |
| `rename` | Yes (by name) | Yes |
| `symlink`, `readlink` | Yes | Yes |
| Hard links | Refused: `NFS4ERR_NOTSUPP` | Refused: `NFS3ERR_NOTSUPP` |
| `readdir` | Yes | `READDIR`, `READDIRPLUS` |
| `truncate`, `ftruncate`, `O_TRUNC` | Yes, stored at once | Yes, stored at once |
| `chmod` | Changes the file's rights list. `EPERM` without an identity; see [Modes, owners and ACLs](#modes-owners-and-acls) | The same |
| `chown`, `chgrp` | By name (`NAME@ISSUER`). A number is refused, unless it is what is shown | `EPERM`, unless it is what is shown |
| ACL (`nfs4_getfacl`, `nfs4_setfacl`) | The file's rights list | n/a |
| `utimes` | **Silently ignored** (SETATTR replies OK, nothing changes) | **Silently ignored** (reply OK) |
| `fsync`, `fdatasync` | `COMMIT` stores the file and forces it to disk | `COMMIT` stores the file and forces it to disk |
| `O_CREAT\|O_EXCL` | Yes, on one gateway | The same |
| POSIX locks (`fcntl`) | Yes, on one node: a client at another node does not see them. They are lost when the node restarts. Whoever waits for a lock asks again, in no order | Not served. Mount with `nolock` |
| Extended attributes | **Not implemented**: no GETXATTR/SETXATTR/LISTXATTRS/REMOVEXATTR | n/a |
| `mknod` | n/a | `NFS3ERR_NOTSUPP` |

A client that has said nothing for 90 seconds loses its locks when somebody else wants one of
them, and otherwise after a day. A lock stops only those who ask for locks, never a read or a write.

A node serves up to 16384 machines of one identity, and all machines without one count together. They
share room for about a million open files and locks, with up to 16384 locked ranges in one file. Beyond
that `open` and `fcntl` wait or fail, and the server's log says so.

### Modes, owners and ACLs

Every file has a rights list, the same over every protocol
([mount guide](fuse-mount.md#modes-and-owners)). The mode, owner and group that `ls -l` shows are
worked out from it.

With [a certificate that says who the client is](#who-the-client-is) or a Kerberos ticket, modes work as on a mount: a new
file is its maker's, `chmod` changes its list, and a private mode is private. Over NFSv4 the owner is shown
by name. Over NFSv3 a file of the client's own identity is shown with the user number that the first call
by somebody other than root had, and everybody else's as `nobody` (65534). A connection ends with its
certificate, so where several users share a mount that number can change with the next one. It decides
nothing at the server, but programs that compare owners (`git`, `ssh`) can refuse files. Use NFSv4 there.

**With neither a request has no identity.** It may do what the list gives to `anyone`, and nothing else.
For `chmod` that means:

- `chmod` to the mode that is shown succeeds. Any other is "Operation not permitted", unless the
  list gives `anyone` the right `rights` and the file has an owner.
- A new file can be opened with any mode, or no program could make one. Only what `chmod` says
  afterwards tells whether a file is closed.
- `cp -p`, `install -m` and `tar -p` copy the content and then complain about the mode.
- A file that is made with a private mode (`umask 077`, `mktemp`) is **not** private: without an
  identity there is nobody to have it alone. Give the bucket or the directory a list that `anyone`
  cannot read, and use a mount with a token or S3 for such data.

To unpack archives as root over NFSv4, set `Domain = kiseki.local` in the client's `/etc/idmapd.conf`.
A `chown` to a number is refused, and from then on Linux sends names: with another domain, root's own
files are refused too.

`nfs4_getfacl` shows the rights list. Two things differ from other servers: the rights `read` and
`write` of a directory itself are the bits for named attributes, and an entry with only
half of a right is refused: `w` goes with `a`, and `C` with `o`. So it is
`nfs4_setfacl -a A::bob@https://login.example:rwa file`.

## What is not there

| Not there | What happens |
|---|---|
| A bucket other than `default`, a tenant other than the first | Use S3 or a FUSE mount |
| Files of 4 GiB and more | `EFBIG`. The limit is lower on a node with little memory: half of `KISEKI_WRITE_MEMORY_MB`, so a twelfth of the node's memory by default |
| Setting times | `touch -d` reports success and changes nothing |
| Locks across nodes | Let all clients that lock the same files mount the same node |
| Hard links, extended attributes, `mknod` | Refused |
| POSIX ACLs (POSIX.1e) | Rights lists in the manner of NFSv4 ACLs instead |
| Shared memory for writing (`mmap`) between machines | Map files for reading only |
| `ALLOCATE`, `COPY`, `DEALLOCATE`, `READ_PLUS`, `SEEK` of NFSv4.2 | `NFS4ERR_NOTSUPP`. Clients then copy by reading and writing |

## What is slow

**Each `COMMIT`, `CLOSE` or stable write stores the whole file again**, and the first write
after it reads the whole file. A program that calls `fsync` after every small write to a large
file, or uses `O_SYNC` or `O_DIRECT`, is slow. Write a large file in one go.

The memory for what is not stored yet is limited for the node, and one tenant gets half of it
([`KISEKI_WRITE_MEMORY_MB`](../reference/settings.md)). Beyond that, writes wait.
