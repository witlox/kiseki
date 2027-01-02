# Inside a tenant nobody is told apart, and no permission is checked

**Status** (2027-01-02): **closed.** ADR-059 is built: a request shows whose it is over
S3, the native protocol, FUSE and NFS.

**Earlier status:** open. The owner decided on 2026-12-26 that it has to be built (ADR-059).
Since 2026-12-27 every operation of every surface asks for rights that the tenant's admin
sets (step 3). No request can show an identity yet (steps 4, 5, 8 and 9), so everybody of a
tenant still has the same rights. What follows describes the code of 2026-12-26.
**Date:** 2026-12-26
**From:** the owner's questions on ADR-058, answered from the source
**To:** analyst (invariants, theorem), then architect (ADR)
**Severity:** high. Whoever holds any credential of a tenant can read, change
and delete all of that tenant's data, over every protocol.

## What the code does (read 2026-12-26)

| Surface | Whom it knows | What it checks |
|---|---|---|
| S3 | the tenant (ADR-058) | the tenant |
| Native API, FUSE | the tenant, by its certificate | the tenant |
| NFS, pNFS DS | the bootstrap tenant | nothing below it: `NfsContext::access` grants every right on a file or directory. The client's `AUTH_SYS` credential is read and dropped (`nfs_xdr.rs`, `_cred`); `nfs_auth.rs` has no caller in production |

- Files are shown as uid 0, gid 0, 0644, directories as 0755
  (`nfs_ops.rs::attrs_of`). That is not stored and not enforced, but **looks
  like a rule**.
- `PosixAttrs` in the log's format has a place for owner and mode; nothing sets
  it. FUSE refuses `chown`, and a `chmod` there lasts as long as the mount.
- `kiseki-control/src/idp.rs::validate_jwt` can check a token of the tenant's
  own identity provider and has no caller.

## What the specification says

- ADR-013: `chmod` and `chown` are "stored in delta attributes". It does not
  say that anything is enforced, and rules POSIX ACLs out. ADR-014 rules bucket
  policies out, since "Kiseki uses its own IAM/policy model"; there is none.
- `theorem.md` D10 names workloads and tenant admins as principals, but `I-T1`
  and clause (N) separate tenants only. `I-Auth2` makes the second stage
  optional. So no invariant is broken: **the gap is in the specification.**

## The owner's decision (2026-12-26)

"we shouldn't take shortcuts here, because thats how data leaks happen. the
identity and acl's are needed". An identity is a person, a job or a service; it
is passed through from the tenant's provider and not kept here.

This overrides ADR-013 and ADR-014 where they rule ACLs and policies out. Both
get an amendment that points to the new decision, not a rival text.

## To be settled in the design

1. The invariants and a clause of the theorem. (N) cannot carry it: it speaks of
   principals without the tenant's key, and D10 gives every workload that key. So
   there are new safety lemmas, a decision kernel with its bridge, and the 45 grow.
2. One model of rights for all protocols (decided 2026-12-26: a list in the manner
   of NFSv4 ACLs; a tenant's admin manages rights and does not read everything),
   one check in the gateway, and no way
   around it: reads, writes, listings, renames, layouts, handles and uploads
   that are open, caches, and the pNFS data server.
3. ~~What a request without an identity may do.~~ Decided 2026-12-26: nothing, unless the
   tenant's admin has said otherwise.
4. The long-lived access keys of ADR-058: today they stand for the whole tenant.
5. `I-T1`'s "no delegation tokens" beside a key that is derived from a token.
6. NFS: `AUTH_SYS` is a claim. A certificate per identity or Kerberos; the
   specification has neither.
7. What exists already: files without an owner. No production installs exist.
8. How long after a change of rights or groups an old answer may still hold.
