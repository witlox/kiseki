# ADR-013: POSIX Semantics Scope

**Status**: Accepted
**Date**: 2026-04-17
**Context**: A-ADV-4 (POSIX semantics depth)

## Decision

POSIX support via FUSE with explicit compatibility matrix.

### Supported (full semantics)

| Operation | Notes |
|---|---|
| open, close, read, write | Standard file I/O |
| create, unlink, mkdir, rmdir | Directory operations |
| rename (within namespace) | Atomic within shard |
| stat, fstat, lstat | File metadata |
| chmod, chown | Permission changes (stored in delta attributes) |
| readdir, readdirplus | Directory listing from view |
| symlink, readlink | Stored as inline data in delta |
| truncate, ftruncate | Composition resize |
| fsync, fdatasync | Flush to durable (delta committed) |
| extended attributes (xattr) | getxattr, setxattr, listxattr, removexattr |
| POSIX file locks (fcntl) | Per-gateway lock state |
| O_APPEND | Atomic append via delta. Ist: not atomic between two clients, see "Two clients write to one file" |
| O_CREAT, O_EXCL | Atomic create-if-not-exists |

### Supported (limited semantics)

| Operation | Limitation |
|---|---|
| rename (cross-namespace) | Returns EXDEV (ADR: I-L8) |
| hard links | Within namespace only; cross-namespace returns EXDEV |
| sparse files | Holes tracked in composition; zero-fill on read |
| O_DIRECT | Bypasses client cache but still goes through FUSE |
| flock (advisory) | Best-effort; not guaranteed across gateway failover |

#### Renaming a directory with something in it is not built (ist, 2026-12-24)

It is refused with `EXDEV`, on which `mv` copies and removes. Each name below the
directory is an entry of its own in the log, so they do not move at once yet. An
empty directory and a file are renamed atomically.

#### Directories and symlinks are rows in the log (ist, 2026-12-24)

MKDIR and SYMLINK answer once the log has them, and of two at one name the first
in the log wins. They need the namespace in one shard, as files do, and are refused with more
(`NOTSUPP`). S3 and the native API do not see them. An S3 PUT to a directory's name is
refused with 409; a key `a/x` from S3 is not reachable over NFS until the directory
`a` is made. A file is in the log from its CREATE on, and what is written to it is stored as a new object
that takes the name the file has by then. The log says which file each object is a version of, so a handle
leads to its file on every node, after a restart, and whatever name the file has by now; it is `STALE` once the file is removed or replaced.
mtime and ctime are when the file was last stored. S3 and the native API see an empty file as an empty object.

#### Two clients write to one file (ist, 2026-12-25)

A server stores a file as a whole, and a client writes a part of it. So a new version says in the
log which object it was made from, and does nothing if the file is another one by then. The server
then reads the file again, changes the same parts of it and stores that. Bytes that one client wrote
stay unless another one writes the same bytes, whichever servers the two use. The same holds against an S3 PUT to the
file's name. After 16 refusals in a row the client is told to ask again. `O_APPEND` from two
clients at once is **not** atomic, whatever the table above says: each client says where its bytes
go, as in NFS.

#### Hard links are not built (ist, 2026-12-23)

The row above is the target, and it stands. The NFS server refuses LINK with
`NFS4ERR_NOTSUPP` / `NFS3ERR_NOTSUPP` and reports `LINK_SUPPORT` as false. The log gives an
object one name, so a hard link lived in one gateway's memory only: no other node had it, a
restart lost it, and removing the target deleted the data of both names. Building it needs an
object that can have several names in the log. See
`specs/escalations/2026-12-23-hard-links-are-not-built.md`.

### Not supported

| Operation | Reason |
|---|---|
| mmap (shared, writable) | Distributed shared writable mmap requires page-level coherence — not tractable for a distributed system at HPC scale. Read-only mmap is supported. **The FUSE client returns ENOTSUP with a log message: "writable shared mmap not supported; use write() instead."** |
| ACLs (POSIX.1e) | Unix permissions only (uid/gid/mode). POSIX ACLs add complexity without significant benefit for the target workload. Revisit if needed. |
| chroot, pivot_root | Filesystem-level operations, not meaningful for FUSE mount |

## Consequences

- mmap restriction documented prominently (HPC users expect it)
- Read-only mmap works (useful for model loading)
- Writable mmap requires application changes (use write() instead)
- No POSIX ACLs simplifies the permission model

## Write-ack consistency (ADR-047 amendment, 2026-05-29)

POSIX / NFS / FUSE are **synchronous-apply** surfaces: `close()` / `fsync()` /
the streaming CommitStream block until the write's intent is *applied*
(visible) on the owning shard — preserving **close-to-open** consistency (a
subsequent `open()` on any node sees the closed file's data). The ADR-047
decoupled-write-ack relaxation (ack on quorum-durable intent, ordering
applied asynchronously) does **NOT** apply to these surfaces; they keep the
strict path. They still benefit from #137 (parallel chunk store) + EC/Raft
parallelization — just not the async ack. The relaxation is granted only to
surfaces whose own contract tolerates bounded-stale visibility
(S3/object/native — ADR-014). Rationale + the per-surface split: ADR-047 §F-3.
