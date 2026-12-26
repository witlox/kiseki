# FUSE Mount

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

The Kiseki native client (`kiseki-client`) can mount a Kiseki namespace
as a local filesystem through FUSE. This page has two parts:

- **What ships today**: the binary, flags and behaviour verified against
  `crates/kiseki-client/src/bin/kiseki_client.rs` and
  `crates/kiseki-client/src/fuse_daemon.rs`.
- **Designed, not built**: the ADR-013 / ADR-031 / ADR-008 behaviour the
  mount is meant to have. It is kept here for design intent and is
  clearly labelled.

> **Warning** — the FUSE client sends file data in **plaintext over
> plaintext TCP** to the server. `kiseki-client mount` always dials
> `NativeRemoteGateway::connect_plaintext`, and the client does no
> encryption: the server's gateway encrypts at rest. Use it only on a
> trusted network. Recorded in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) §2.

## What ships today

### Building

The mount needs the `fuse` and `native` features, and a `kiseki://`
endpoint (or `--seeds`). A mount over the S3 listener (`http(s)://`) is
refused: its writes would be fast-acked and its reads would not be
POSIX-consistent (ADR-047 F-3, I-V3).

```bash
cargo build --release -p kiseki-client --bin kiseki-client --features fuse,native
```

A binary built without the matching feature refuses that endpoint scheme
with an explicit error, rather than falling back to a sandbox.

This builds `kiseki-fuse` and `kiseki-fuse-sys` against `libfuse3`
(`fuse_lowlevel.h`, see [ADR-043](../decisions/adr/043-system-library-ffi.md)).
The build host needs the FUSE 3 headers/library and `libclang` (for
`bindgen`):

- **Linux (Debian/Ubuntu)**: `apt-get install fuse3 libfuse3-dev libclang-dev pkg-config`
- **Linux (Fedora/RHEL)**: `dnf install fuse3 fuse3-devel clang-libs pkgconf-pkg-config`

The `kiseki-fuse` session wrapper enforces:

- exactly-once `ReplySlot` finalization (`EIO` fallback on drop);
- panic/cancellation isolation with guaranteed `in_flight` slot release;
- `ZeroOnCancel` buffer zeroization;
- non-blocking `EAGAIN` backpressure;
- bounded watchdog crash recovery.

These are `I-FUSE-1..8`, specified and proven in
`inplace_fuse_safety_kernel`; see
[Formal Verification (Lean 4)](../architecture/formal-verification.md).

### Mounting

```bash
# Native TCP-framed endpoint (ADR-042). The server's TCP-framed listener
# binds 0.0.0.0:9103.
kiseki-client mount \
    --endpoint kiseki://storage-1:9103 \
    --mountpoint /mnt/kiseki

# Multi-seed dial: the first seed that accepts a connection wins
# (native kiseki:// only).
kiseki-client mount \
    --seeds storage-1:9103,storage-2:9103,storage-3:9103 \
    --mountpoint /mnt/kiseki

# In-process sandbox, no server (development only).
kiseki-client mount --in-memory --mountpoint /mnt/kiseki
```

The Docker Compose stack does not publish port 9103.

| Flag | Effect |
|------|--------|
| `--endpoint <url>` | `kiseki://host:port` (native). `http(s)://` is refused for a mount |
| `--seeds h1,h2,...` | Multi-seed dial; takes precedence over `--endpoint` |
| `--mountpoint <path>` | Required |
| `--in-memory` | In-process sandbox; mutually exclusive with `--endpoint` / `--seeds` |
| `--read-only` | Mount read-only (default is read-write); writes fail with `EROFS` |
| `--read-write` | Compatibility alias for the default |
| `--cache-mode <mode>` | Accepted and printed, but has **no effect**: the mount does not use the client cache |
| `--cache-dir <path>` | Accepted, but has **no effect** |

`KISEKI_NATIVE_GATEWAY_POOL` sets the number of native connections
(default 16).

The mount always serves the bootstrap tenant's namespace `default`, the
same namespace as the NFS export and the S3 bucket `default`.

There are no `-o key=value` mount options, and no
`KISEKI_CACHE_META_TTL_MS` / `KISEKI_CACHE_POOL_ID` environment
variables.

### Client diagnostics

```bash
kiseki-client --version
kiseki-client whoami                       # scrapes /admin/whoami, falls back to /cluster/info
kiseki-client namespaces list --access-request ID   # /admin/tenants/namespaces, with the tenant's approval
kiseki-client quota                        # scrapes /metrics (gateway-counter usage proxy)
kiseki-client topology                     # scrapes /admin/topology/shards
```

Each takes an optional `--endpoint URL`. The default is `KISEKI_ENDPOINT`,
or `http://localhost:9090`. The client sends no Bearer token. `whoami`,
`namespaces` and `topology` hit admin-tier routes, so they fail unless the
server runs with `KISEKI_ADMIN_AUTH_DISABLED=true` (see
[REST API](../api/rest.md)).

### Supported operations

Names, directories, sizes and content are the server's (ADR-042 §1.1). Every
mount of a namespace, on whichever node, and every NFS client sees the same
files, and they are there after an unmount. The mount keeps two things of its
own: writes that are not sent yet, and permission bits.

| Operation | What ships |
|-----------|------------|
| `read`, `write`, `open`, `close`, `create`, `unlink` | Yes. Writes are kept in memory per file and sent on `close` and `fsync` |
| `mkdir`, `rmdir`, `readdir`, `rename` | Yes, also into another directory. A rename to a name of another shard, and of a directory that is not empty, answers `EXDEV`; `mv` then copies |
| `symlink`, `readlink` | Yes, targets of up to 4096 bytes |
| `truncate`, `ftruncate`, `O_TRUNC` | Yes |
| `O_CREAT\|O_EXCL` | Yes, across all clients |
| `chmod` | Kept by this mount until it ends. No server stores it, and nothing is decided by it |
| `chown`, `utimes` | **`EOPNOTSUPP`** |
| Hard links | **Not implemented** ([ADR-013](../decisions/adr/013-posix-semantics-scope.md)) |
| Extended attributes | **Not implemented**: the `kiseki-fuse` defaults reply `NotImplemented` |
| POSIX locks | **Not implemented** in the daemon |
| `fsync` | Sends the file's writes and returns when the server has them on disk |
| `O_DIRECT` | Honoured: the file is opened with FUSE `direct_io` and bypasses the kernel page cache |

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
- An error of `close` or `fsync` means that writes were lost. Every program
  that had the file open then gets `EIO` until it opens it again.
- An error of `unlink`, `rmdir`, `rename` or a truncation after a lost connection
  can mean that it was done. Look before you do it again.
- A name that is not UTF-8 is refused (`EILSEQ`).
- Do not mount anything below the mount: when the tenant's key is destroyed, or
  not confirmed for 300 s, that is detached.
- The mount refuses to start with `FUSE_URING_ENABLE` set.
- Names and sizes are asked of the server each time they are used; the kernel
  keeps none of them. A long path costs one request for each part.

### Unmounting

```bash
fusermount -u /mnt/kiseki    # Linux
umount /mnt/kiseki           # macOS
```

At mount time the client evicts a stale FUSE mount left on the same
mountpoint by a daemon that died without unmounting.

## Designed, not built

Everything below is specified (ADR-013 POSIX scope, ADR-031 client cache,
ADR-008 discovery and transport) but not implemented in the shipped mount.

### Client-side encryption

Specified: the native client would do client-side encryption so that
plaintext never leaves the workload process. Today the client sends
plaintext, and the server's gateway encrypts.

### Cache modes on the mount

Specified (ADR-031): the mount would use the client cache, with these
modes:

| Mode | Best for | Behavior |
|------|----------|----------|
| `pinned` | Training (epoch reuse), inference (model weights) | Chunks retained until explicit release. Populated via staging. |
| `organic` | Mixed workloads, interactive use | LRU with usage-weighted retention. Default. |
| `bypass` | Streaming ingest, checkpoint writes, one-shot scans | No caching. |

The mount would also wipe its L2 cache pool on clean unmount, and a
`kiseki-cache-scrub` service would clean pools orphaned by crashes. None
of this is wired: `KisekiFuse::new` takes no cache, and there is no
`kiseki-cache-scrub` binary. See [Client Cache & Staging](client-cache.md)
for what the cache library does ship.

### POSIX operations (ADR-013)

| Operation | Specified behaviour |
|-----------|---------------------|
| `chown` | Stored in delta attributes |
| Hard links | Within namespace; cross-namespace returns `EXDEV` |
| `xattr` | `getxattr`, `setxattr`, `listxattr`, `removexattr` |

Writable shared `mmap` and POSIX ACLs are out of scope by design
(ADR-013). The daemon has no mmap-specific handler.

### Transport selection (ADR-008)

Specified: the client would pick the fastest transport automatically
(libfabric/CXI, then RDMA verbs, then TCP+TLS). Today `kiseki-client
mount` always uses the native TCP-framed binding over plaintext TCP, so it
cannot mount a cluster that has TLS configured (that listener requires
mTLS). The
server side has a binding selector (`KISEKI_NATIVE_TRANSPORT={grpc|tcp|ibverbs|libfabric|auto}`)
that decides which native listeners the server spawns. It does not
change what the mount dials.
