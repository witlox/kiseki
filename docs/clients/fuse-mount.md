# FUSE Mount

`kiseki-client mount` shows a bucket as a directory. It is the way for several machines to
share files with the guarantees of a file system, and the one that has an identity for each
mount.

What you need:

- a machine with Linux, FUSE 3 (`fusermount3`), and `kiseki-client` from the release;
- the cluster's CA, the tenant's certificate and its key;
- mostly a token of your identity provider ([who the mount is](#who-the-mount-is));
- rights on the bucket ([identities and rights](../secure/identities-and-rights.md)).

**The storage node sees the content.** A mount sends it over TLS, and the node encrypts it
before it stores it. Only [`kiseki-client get --decrypt-here`](#one-object-without-a-mount)
gets content that the node has not opened.

## Mounting

```bash
kiseki-client mount \
    --endpoint kiseki://storage-1.example.org:9103 \
    --ca /etc/kiseki/ca.pem --cert /etc/kiseki/tenant.pem --key /etc/kiseki/tenant.key \
    --token-file /run/user/1000/kiseki.token \
    --namespace datasets \
    --mountpoint /mnt/kiseki
```

The program stays in the foreground. In another shell `ls /mnt/kiseki` shows the bucket.
"Permission denied" means that nobody has set rights yet, or not for you.

`--seeds storage-1:9103,storage-2:9103` in place of `--endpoint` names several nodes: the
first that accepts is taken.

To look around without a cluster, `kiseki-client mount --in-memory --mountpoint /mnt/kiseki`
mounts an empty file system in the memory of the program. What is written there is lost.

| Flag | Effect |
|------|--------|
| `--endpoint <url>` | `kiseki://host:port` (native). `http(s)://` is refused for a mount |
| `--seeds h1,h2,...` | Multi-seed dial; takes precedence over `--endpoint` |
| `--mountpoint <path>` | Required |
| `--ca`, `--cert`, `--key <file>` | For a cluster that has TLS, see [TLS](#tls) |
| `--token-file <file>` | As whom the mount acts inside the tenant, see [Who the mount is](#who-the-mount-is) |
| `--namespace <name>` | Bucket to mount (default `default`) |
| `--in-memory` | In-process sandbox; mutually exclusive with `--endpoint` / `--seeds` |
| `--read-only` | Mount read-only (default is read-write); writes fail with `EROFS` |
| `--read-write` | Compatibility alias for the default |
| `--cache-dir <path>` | Keep what is read on this disk, sealed, as far as the admins allow it, see [Client Cache](client-cache.md) |
| `--cache-mode <mode>`, `--cache-max <bytes>` | What the cache keeps, and how much at most. Only with `--cache-dir`, but `bypass` is taken without it too |

There are no `-o key=value` options. `KISEKI_NATIVE_GATEWAY_POOL` sets the number of
connections (default 16).

## TLS

A cluster that has TLS takes connections with a certificate only (mTLS).
Give the client the cluster's CA, the tenant's certificate and its key, as
options or in the variables that a storage node reads, too:

```bash
kiseki-client mount \
    --endpoint kiseki://storage-1.example.org:9103 \
    --ca /etc/kiseki/ca.pem --cert /etc/kiseki/tenant.pem --key /etc/kiseki/tenant.key \
    --mountpoint /mnt/kiseki
# or KISEKI_CA_PATH, KISEKI_CERT_PATH, KISEKI_KEY_PATH
```

- All three or none. Some of them only is an error, and the client never
  falls back to a connection without TLS.
- The certificate says which tenant is mounted
  (`spiffe://kiseki/tenant/<tenant id>`). The bucket has to be that
  tenant's.
- The name in the endpoint has to be in the server's certificate, and that
  has to be a storage node's (`spiffe://cluster/fabric/...`): a tenant's
  certificate comes from the same CA and is not enough.
- The files are read at each new connection, and the client opens new ones 30 seconds
  before the certificate expires. Replace the files earlier than that, and the mount goes on. The new certificate has to be
  of the same tenant.
- Only the owner should be able to read the key file. The client does not
  check that.
- The client has no list of revoked certificates. A node whose certificate
  was revoked is still trusted by it.

Without these options nothing is encrypted on the network, and the mount is the bootstrap
tenant's. That works only with a [development server](../install/try-it.md).

## Who the mount is

A bucket is closed until its tenant's admin sets rights
([identities and rights](../secure/identities-and-rights.md)). Until then a mount of it is told "permission
denied". Only the development setups (a single node, or `KISEKI_PROFILE=dev` without TLS)
need no list.

The certificate says which tenant is mounted. Who it is inside the tenant says a token of
the tenant's own identity provider
([`kiseki-admin identity-provider`](../reference/cli.md#identity-provider)), which the client
reads from a file:

```bash
kiseki-client mount \
    --endpoint kiseki://storage-1.example.org:9103 \
    --ca /etc/kiseki/ca.pem --cert /etc/kiseki/tenant.pem --key /etc/kiseki/tenant.key \
    --token-file /run/user/1000/kiseki.token \
    --mountpoint /mnt/kiseki
# or KISEKI_TOKEN_FILE
```

- Without a token the mount has what the lists of rights give `anyone`, and everything
  that they deny to somebody is denied to it.
- It needs TLS: whoever sees a token on the network could use it.
- **The mount is one identity for everybody who reaches it.** Only the user who mounted
  it reaches it.
- The file is read again every 10 seconds. Replace it at least that long before the token
  expires: write the new one beside it and rename it, so that the client never reads half
  of one.
- The mount stays whom it started as. If the file names somebody else, the client says so
  on its standard error and keeps the token that it has. Mount again to be somebody else.
- A token that does not hold when the mount starts ends the client, with the reason. If it
  ends holding later (it has expired, or the tenant's admin has ended it), programs are told
  "permission denied" until the file has one that holds. What a program has written before
  that waits up to 30 seconds for it; after that the `close` or `fsync` fails, and the data
  that was not stored is lost, as after any failed `fsync`.
- After 300 seconds without a token that holds, the mount drops what it has read and answers
  every program with an I/O error. It goes on within 30 seconds of a good token.
- Only the owner should be able to read the file. The client does not check that.

## What works

Names, directories, sizes and content are the server's. Every
mount of a namespace, on whichever node, and every NFS client sees the same
files, and they are there after an unmount. The mount keeps one thing of its
own: writes that are not sent yet.

| Operation | What it does |
|-----------|------------|
| `read`, `write`, `open`, `close`, `create`, `unlink` | Yes. Writes are kept in memory per file and sent on `close` and `fsync`. A file has to stay below 4 GiB: see [Large files](#large-files) |
| `mkdir`, `rmdir`, `readdir`, `rename` | Yes, also into another directory. A rename to a name of another shard, and of a directory that is not empty, answers `EXDEV`; `mv` then copies |
| `symlink`, `readlink` | Yes, targets of up to 4096 bytes |
| `truncate`, `ftruncate`, `O_TRUNC` | Yes |
| `O_CREAT\|O_EXCL` | Yes, across all clients |
| `chmod` | Changes the file's rights list, for every protocol. See [Modes and owners](#modes-and-owners) |
| `chown`, `chgrp` | Only to the user and group that are shown already, else `EPERM`. By name with `kiseki-client rights` |
| `utimes` | **`EOPNOTSUPP`** |
| Hard links, extended attributes, POSIX locks across machines | **Not there** |
| `fsync` | Sends the file's writes and returns when the server has them on disk |
| `O_DIRECT` | Honoured: the file is opened with FUSE `direct_io` and bypasses the kernel page cache |

### Large files

- **A file of 4 GiB or more cannot be written through a mount**: `EFBIG`, "File too large". A node with less than 48 GiB
  of memory takes less than that, by default a twelfth of its memory
  ([the setting](../reference/settings.md#memory-for-unstored-writes)). Write larger files over [S3](s3.md), in parts.
- **Each `fsync` and `close` after a write stores the whole file again** at the server, also if one byte changed. Write a large file in
  one go, and do not sync after every small piece.

### Several machines

What to know when several machines use the same files:

- **Close-to-open.** What a program wrote is visible to every `open` that
  begins after its `close` or `fsync` returned, on any mount and over NFS. A
  file that is open already may go on showing older content.
- Two programs on two machines can write different parts of one file. Each
  mount sends the bytes that its programs wrote, not the whole file.
- `O_APPEND` from two machines **at once** is not atomic: one can overwrite the
  other. Appends that follow each other are safe, also through files that both
  keep open, if each program syncs (`fsync`) before the other one writes. A file
  opened with `O_APPEND` cannot be mapped as shared memory, and `O_APPEND` with
  `O_DIRECT` is refused (`EINVAL`).
- A file that is removed while a program has it open cannot be read on
  (`ESTALE`). There is no hidden copy, as an NFS client would keep one.
- After an error of `close` or `fsync` the writes since the last one that did
  not fail may be stored, in whole or in part, or not at all. Look before you
  write them again. Every program that had the file open then gets `EIO` until
  it opens it again.
- `write` and a truncation to a greater length fail with `EDQUOT` ("Disk quota exceeded") when the tenant or the bucket may not have
  more ([quota](../reference/cli.md#quota)). What was written before stays, and is stored.
- When the tenant asks for more operations a second than [it may](../reference/cli.md#quota), everything on the mount waits its turn. Writing does not fail for it.
  A `read` that is not let in for 30 s fails with `EIO`, and so can everything else that does not write.
- An error of `unlink`, `rmdir`, `rename` or a truncation after a lost connection
  can mean that it was done. Look before you do it again.
- A name that is not UTF-8 is refused (`EILSEQ`).
- Do not mount anything below the mount: when the tenant's key is destroyed, or
  not confirmed for 300 s, that is detached.
- The mount refuses to start with `FUSE_URING_ENABLE` set.
- Names and sizes are asked of the server each time they are used; the kernel
  keeps none of them. A long path costs one request for each part.

## When a server does not answer

- A read asks for up to 30 seconds and then fails with an I/O error (`EIO`). The kernel may ask
  once more before it tells the program, so that can take a minute.
- You can stop a program that waits for a read. Ctrl-C does not stop one that handles it itself,
  as Python and `dd` do; `kill` does. If the mount cannot see the program, as with one in another
  container, it ends with the read, after 30 seconds at the latest.
- Reads that wait hold up nothing else on the mount, up to 256 through the kernel's cache and 1024
  altogether. A read beyond 1024 fails at once with `EIO`. The kernel may allow a mount that root
  did not make fewer than 256 (`/sys/module/fuse/parameters/max_user_bgreq`).
- Writes and changes to names wait up to 90 seconds for each answer, and ten that wait at a time
  hold up the rest.

## Modes and owners

Who may do what with a file is decided by its rights list, over every protocol. The mode, the
owner and the group that `ls -l` shows are worked out from that list, and `chmod` changes the list.

- A file belongs to the identity that made it. The mount shows files of its own identity as
  yours (the user who mounted), other people's as `65534` (`nobody`), and `0` where nobody is named.
- Its group is shown as a large number of the server's, which differs for each group and means
  nothing to your system. If a group of your system has the same number, `ls` shows that name. If the list names no group, your own is shown.
- `chown` and `chgrp` accept only the numbers that are shown already. Use `kiseki-client rights owner`
  and `group` for others.
- `chmod go= file` takes it from everybody but the owner. Who may delete it stays: that is not in a
  mode. `chmod 644 file` opens it to every identity of the tenant, and never to requests without one.
- **Somebody whom the list denies something is not let in by a mode**, also if they are in the group.
  What it denies everybody, or the file's own group, a mode says anew. To keep a group out whatever the
  mode, deny it before any entry that allows it something: then it is not the file's group.
- A mode without `w` for the owner does not stop the owner's writes over other protocols.
- The bits in the middle are the group's, if the list names one. Without one they show what
  others have, and setting them does nothing.
- **What a program asks for when it makes a file can only close it**: `0600` or `0700`
  closes it, and `0640` or `0750` closes it to those whom the list does not name (a umask of `027` or `077`
  makes programs ask for that). `0644` does not open anything, since nearly every program says that. What the
  directory hands down holds then. A private mode closes nothing if the mount has no identity
  (no `--token-file`), shows the certificate of a tenant's admin, or uses a server of one node.
- **Times cannot be set.** `touch` on a file that is there fails, and so do parts of these:
  - `cp -p`, `cp -a`, `rsync -a` and `mv` from another file system copy the content, say that they
    could not keep the times, and leave the file open to its owner only. Set the mode afterwards.
    `cp -r --preserve=mode` and `rsync -rlp` keep the mode and do not try to keep times.
  - `tar -x` ends with an error. With `-m` it does not try to keep times.
- **On a mount without a token nobody can change a mode**, unless the list lets `anyone` change rights. Then:
  - `cp` and `cp -r` work. `rsync -rl` and `tar -xm` copy the content too, and end with an error.
  - **`rsync -a`, and every `rsync` with `-p`, copies no files.** `git init` and `git clone` fail.
  - For more than reading and writing plain files, give the mount [a token](#who-the-mount-is).
- `df` ends with "Function not implemented". An administrator of the cluster sees the space with `kiseki-admin capacity`.
- Setuid, setgid and the sticky bit are not kept.
- On a server of one node, and for the bucket's own directory, only the mode that is shown
  already can be set.

`kiseki-client rights` shows and changes the list itself, without a mount. It takes `--endpoint`,
`--namespace`, `--ca`, `--cert`, `--key` and `--token-file` as `mount` does, and paths as they are in
the bucket:

```bash
kiseki-client rights show data/run7 ... > list      # list, mode, owner, group
kiseki-client rights set data/run7 list ...         # put the changed list in its place
kiseki-client rights apply data/run7 ...            # hand it down to everything below
kiseki-client rights owner data/run7 identity:https://idp.example#alice ...
kiseki-client rights group data/run7 group:https://idp.example#team ...
```

- The lines are those of [`kiseki-admin rights`](../reference/cli.md#rights).
- Keep the `change` line. If somebody else has changed the list since, `set` is refused, and you
  look again. Without that line it is refused if there is a list.
- A changed list of a directory counts for what is made there afterwards. `apply` brings it to
  what is there already, each file with its own owner. **That also opens what somebody below had
  closed on purpose.** It names what it could not change, and ends with an error then.
- An object that came over S3 can have directories in its name that nobody made, as `data/run7/x/y`
  without `data/run7/x`. A mount does not show it. `show`, `set` and `apply` find it: it goes by the
  nearest directory above it that there is.
- `apply` reaches what you may list, and does not say that there is more.
- Every change is recorded in the audit log before it is made.

## Unmounting

```bash
fusermount3 -u /mnt/kiseki
```

Close your files first: writes that are not stored are sent by `close`. If a client died
without unmounting, the next mount on that directory removes what it left.

## One object, without a mount

```bash
kiseki-client get datasets/run7/model.bin model.bin \
    --endpoint kiseki://storage-1.example.org:9103 \
    --ca ca.pem --cert tenant.pem --key tenant.key --token-file token
```

Without a file name it writes to the output. `model.bin` is there once all of it is.

With `--decrypt-here` the node sends the object as it is stored, and this program decrypts it.
That relieves the nodes. An admin of the tenant and one of the cluster have to allow it for the
bucket ([`kiseki-admin client-keys`](../reference/cli.md#client-keys)). See
[`get`](../reference/cli.md#get) for the details and for `--sealed-link`.

## What is not there

- **The client does not encrypt what it writes.** The storage node does.
- Setting times, hard links, extended attributes, locks between machines, and shared memory
  for writing (`mmap`) between machines.
- RDMA and other fast networks: a mount uses TCP.
- Other systems than Linux: releases are built for Linux only.
