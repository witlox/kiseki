# An NFS write to a file that already has data replaces that data with zeros

**Status:** FIXED 2026-12-23 for NFSv3 and NFSv4: part 1 by the logged rename, part 2 by the write
buffers (both I-V2, slice 2). **OPEN for the pNFS data server**, see the end.
**Found:** 2026-12-23, while making an NFS rename survive a restart (I-V2).
**Severity:** High. Acknowledged data is lost and nothing reports it.

NFS writes are collected per handle in `NfsContext::write_buffers` and become
one object when they are flushed: on COMMIT for NFSv3, on CLOSE for NFSv4.

1. **A flush took the name off the writer's handle.** `DirectoryIndex::insert`
   dropped the handle the file had before, which is the one the writer has
   open. Its next flush made an object without a name, so readers by name kept
   the first part only. Test: `a_file_committed_twice_is_whole_under_its_name`
   (4 bytes instead of 12 before the fix). A LOOKUP that crossed a flush could
   still do it after the first fix; a file now has an identity of its own in
   `dir_index`, and a handle leads to it (`a_lookup_beside_a_flush_leaves_the_writer_its_name`).
2. **A buffer starts empty, whatever the file holds.** `buffer_write` fills the
   space before its offset with zeros, and the flush stores that as the whole
   file. Writing `tail` at offset 8 of `12345678` gives eight zero bytes and
   `tail` (observed, with a probe over `NfsContext`). It affects an append or
   an update in place to an existing file, and on NFSv3 every write after a
   COMMIT, because `reply_commit` releases the buffer.
   Not run yet: the same through a kernel client.

**Default for part 2 (architect):** the first write to a handle without a
buffer loads the file's current contents into it. It is done with the third
part of I-V2's second slice, which reworks these buffers.

**What the default needs besides (found 2026-12-23 by reading, before building it).** The
empty buffer hides that truncation does nothing. SETATTR drops the size on NFSv3 and NFSv4,
and OPEN and CREATE drop it in their attributes. So `echo x > file` is right today only
because the buffer starts empty; with the old contents loaded, the old tail would come back.
Both go in one change:
- SETATTR with a size, and an OPEN that creates with size 0, set the buffer's length.
- The skip in `flush_writes` is "nothing was written since the last flush" (done with the rename);
  a truncation has to count as a write.
- `reply_commit` flushes and then releases the buffer. What another request wrote in between is
  dropped, although it was answered. The release must keep what is not flushed.
- NFSv4 CLOSE releases the buffer of the handle the flush made, not of the one that was written.
  The data of every file written over NFSv4 stays in the server's memory.
- `buffer_write` takes the client's offset as it comes and makes the buffer that long, so one
  WRITE at a very large offset can end the server. It needs a limit, and `NFS4ERR_FBIG` /
  `NFS3ERR_FBIG` past it.
- NFSv4 WRITE answers `FILE_SYNC` and COMMIT answers OK while the data is in this buffer only;
  it is stored on CLOSE. A client may drop its copy, and a crash before the CLOSE loses it.
  NFSv3 answers `UNSTABLE`, which is right. NFSv4 must do the same, and COMMIT must store.

## What was built (2026-12-23)

All of the list above, and what the tests over the wire format found besides
(`crates/kiseki-gateway/tests/nfs_write_buffers.rs`, each on NFSv3 and NFSv4):
- **Creating a file that exists replaced it with an empty one** (NFSv3 CREATE, NFSv4 OPEN with
  `OPEN4_CREATE`), so `echo x >> file` lost the file. It is opened now, cut off only if
  the client gives a size, and GUARDED and EXCLUSIVE answer `EXIST`.
- **Two handles of one file had a buffer each**, and the later flush dropped the other's data.
- **COMMIT did not reach the disk.** NFS never called `fsync_pending()`, and the call would have
  done nothing: `GatewayOps for Arc<G>` did not pass it on, so it was the trait's empty default.
- The write verifier was always zero, so a client could not see that the server had
  restarted without its uncommitted data. It is random per start now, and changes when data that
  could not be stored is dropped.

## The pNFS data server (closed 2026-12-23 by ADR-038 rev 4)

Data servers take no writes any more, and the buffer is deleted. Found before that by reading `pnfs_write_buffer.rs` and `pnfs_ds_server.rs`, not reproduced:
- the first WRITE at an offset into a file that has data fills the space before it with zeros;
- a WRITE below what was already drained answers `NOSPC`;
- a COMMIT that does not end on a chunk boundary probably makes the file read wrongly after the next
  one, because readers compute a chunk's position from its index;
- the write verifier is always zero, and COMMIT answers `IO` where `DELAY` is meant.
