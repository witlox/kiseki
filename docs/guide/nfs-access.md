# NFS Access

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki exposes an NFS gateway on port 2049 (configurable via
`KISEKI_NFS_ADDR`) that serves both NFSv3 and NFSv4.x from one listener.
The gateway translates NFS operations into reads and writes against the
composition store. This page describes what the gateway
(`crates/kiseki-gateway/src/nfs3_server.rs`, `nfs4_server.rs`) does
today. Where that falls short of ADR-013 (POSIX semantics scope), the gap
is labelled "Specified, not built".

> **Warning** — over NFSv4, written data is durable only after `CLOSE`.
> The gateway buffers WRITE data in memory and replies `FILE_SYNC`
> (telling the client the data is stable), and `COMMIT` is a no-op, so
> `fsync(2)` on an NFSv4 mount does **not** force the data to storage. A
> gateway crash before `CLOSE` loses those writes. Recorded in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

## Protocol Support

| Protocol | Status | Notes |
|----------|--------|-------|
| NFSv3 | Served | WRITE replies `UNSTABLE`; `COMMIT` flushes the buffered writes for the handle |
| NFSv4.2 | Served | Sessions, OPEN/CLOSE, LOCK (no LOCKU/LOCKT), pNFS layouts. v4.2 `ALLOCATE`, `COPY`, `DEALLOCATE` and `READ_PLUS` return `NFS4ERR_NOTSUPP` |

## Transport security

TLS is the default. Without a TLS bundle (`KISEKI_CA_PATH`,
`KISEKI_CERT_PATH`, `KISEKI_KEY_PATH`) the server **refuses to start**,
unless both plaintext opt-ins are set: `KISEKI_ALLOW_PLAINTEXT_NFS=true`
and `KISEKI_INSECURE_NFS=true` (ADR-038 §D4.2). Plaintext mode emits a
`SecurityDowngradeEnabled` audit event at every boot, halves the pNFS
layout TTL, and is single-tenant only. The Docker Compose stack sets both
opt-ins.

With a TLS bundle, the gateway wraps every accepted TCP connection in TLS
before any RPC is read. The client-side mount options needed to
interoperate with this (for example Linux `xprtsec=tls`, which uses the
RFC 9289 STARTTLS exchange) have not been verified against this
listener. Test against your kernel before relying on it.

## Mounting

The export is a single namespace (see [Namespace Mapping](#namespace-mapping)).

```bash
# NFSv4.2
mount -t nfs -o vers=4.2,proto=tcp <node>:/ /mnt/kiseki

# NFSv3 — the server runs a minimal portmapper on 0.0.0.0:111 by default
# (KISEKI_PORTMAP_ADDR; "disabled" turns it off). If it cannot bind 111
# it logs a warning and continues; then pass the ports explicitly:
mount -t nfs -o vers=3,proto=tcp,port=2049,mountport=2049 <node>:/ /mnt/kiseki
```

### Docker Compose (Development)

The compose stack publishes port 2049 but not 111. NFSv4.2 works
directly:

```bash
mount -t nfs -o vers=4.2,proto=tcp,port=2049 127.0.0.1:/ /mnt/kiseki
```

## Authentication

**What ships:** AUTH_SYS. There is no RPCSEC_GSS implementation on the
wire.

**Specified, not built:** Kerberos (RPCSEC_GSS: krb5, krb5i, krb5p) for
production. `nfs_auth.rs` defines the credential types and a
`validate_credentials` function, but nothing outside that file calls it,
and there is no RPCSEC_GSS on the wire.

Data at rest is encrypted regardless (invariant I-K1). The gateway
performs tenant-layer encryption: clients send plaintext to the gateway
(over TLS unless the plaintext fallback is enabled), and the gateway
encrypts before writing to the log and chunk store.

## Supported Operations

### What ships

| Operation | NFSv4 | NFSv3 |
|-----------|-------|-------|
| `open`, `close`, `read`, `write` | Yes. Data is buffered and committed on `CLOSE` (see warning) | Yes. Data is buffered and committed on `COMMIT` |
| `create`, `unlink`, `mkdir`, `rmdir` | Yes | Yes |
| `rename` | Yes (by name) | Yes |
| `symlink`, `readlink` | Yes | Yes |
| Hard links | Refused: `NFS4ERR_NOTSUPP` | Refused: `NFS3ERR_NOTSUPP` |
| `readdir` | Yes | `READDIR`, `READDIRPLUS` |
| `chmod` | **Silently ignored**: SETATTR discards every attribute and replies OK | Mode is applied |
| `chown`, `truncate`, `utimes` | **Silently ignored** (SETATTR replies OK, nothing changes) | **Silently ignored** (uid/gid/size/times are parsed and dropped; reply OK) |
| `fsync`, `fdatasync` | **No effect**: `COMMIT` is a no-op | `COMMIT` flushes buffered writes to the gateway |
| POSIX locks (`fcntl`) | `LOCK` only. `LOCKU` and `LOCKT` return `NFS4ERR_OP_ILLEGAL`, so a lock cannot be released or tested | Not checked |
| Extended attributes | **Not implemented**: no GETXATTR/SETXATTR/LISTXATTRS/REMOVEXATTR | n/a |
| `mknod` | n/a | `NFS3ERR_NOTSUPP` |

NFSv4 SETATTR, LOCKU and COMMIT are recorded in the escalation linked
above (§2).

### Specified, not built (ADR-013)

| Operation | Specified behaviour |
|-----------|-----------|
| `fsync`, `fdatasync` | Flush to durable before returning |
| `chmod`, `chown` | Stored in delta attributes |
| `truncate`, `ftruncate` | Composition resize |
| Extended attributes | `getxattr`, `setxattr`, `listxattr`, `removexattr` |
| POSIX file locks (`fcntl`) | Per-gateway lock state, lost on gateway failover |
| `O_APPEND`, `O_CREAT\|O_EXCL` | Atomic via delta |
| `rename` across namespaces | `EXDEV` |
| hard links | Not built yet; refused with `NFS4ERR_NOTSUPP` / `NFS3ERR_NOTSUPP` |
| Sparse files | Holes tracked in the composition; zero-fill on read |

### Not supported by design (ADR-013)

| Operation | Reason |
|-----------|--------|
| Writable shared `mmap` | Distributed shared writable mmap needs page-level coherence that is not tractable at HPC scale. Read-only mmap is the supported pattern. The kernel NFS client handles mmap; the gateway has no mmap-specific code path. |
| POSIX ACLs (POSIX.1e) | Unix permissions only (uid/gid/mode) |

## Namespace Mapping

**What ships:** the NFS listener exports a single namespace, the
bootstrap tenant's namespace `default` (UUIDv5 of `"default"`). The NFS
root `/` is the content of that namespace. The S3 bucket named `default`
maps to the same namespace ID, so objects written to it via S3 appear in
the NFS root.

**Specified, not built:** an NFS root that lists each of the tenant's
namespaces as a top-level directory, matching the S3 bucket mapping.

## Performance Considerations

- **Write path** — writes are buffered per file handle in the gateway and
  written as one composition on `CLOSE` (NFSv4) or `COMMIT` (NFSv3).

- **Large files** — the gateway splits payloads into chunks of at most
  64 MiB (`MAX_PLAINTEXT_PER_CHUNK`). Content-defined chunking (Rabin
  fingerprinting, `specs/ubiquitous-language.md` "Chunk") is specified,
  not built.

## Limitations Summary

1. **NFSv4 durability is on CLOSE**, not on fsync/COMMIT (see warning).
2. **NFSv4 SETATTR is a no-op**: chmod, chown and truncate report success
   and change nothing.
3. **No unlock over NFSv4**: LOCKU and LOCKT are not implemented.
4. **No Kerberos**: AUTH_SYS only.
5. **No extended attributes, no POSIX ACLs, no writable shared mmap.**
6. **One exported namespace** per listener.
