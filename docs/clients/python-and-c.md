# Python and C

Two libraries read and write the files of a bucket without a mount, on Linux. They connect to a
storage node over the native protocol, as the [FUSE mount](fuse-mount.md) does, and are made of the
same code: the same certificate and token, the same rights, the same errors. Use them where a program
cannot have a mount, or wants to hear itself of a write that failed. A program that should not change
needs a mount, and one that talks to other object stores, too, needs [S3](s3.md).

## When data is stored

**What was written is stored once `kiseki_fsync` or `kiseki_file_close` returns `KISEKI_OK`, in Python
once `flush()` or `close()` returns without an exception.** Count on nothing before that. `kiseki_write`
and `Client.write` store before they return.

If one of them fails, what was written since the last one that did not **may be stored, in whole or in
part, or not at all**: the answer can be lost after the node has done it. Every later write by this
handle fails. Open the file again, and look before you write that again. Whoever appends would otherwise
have it twice.

A handle sees what it wrote itself before it is stored. Others see it once it is stored.

**One program at a time appends to a file.** Appending from two programs **at once** is not atomic, as on
[two mounts](fuse-mount.md#what-works): one can overwrite the other, and no call fails. Let
each write a file of its own, or one of them write for all. Appends that follow each other are safe,
also through files that both keep open, if each program stores before the other one writes. Two programs
may write different parts of one file.

**To replace a file**, write another name and rename it. `Client.write(path, data)` does as Python's
`open(path, "wb")`: first it cuts the file, and then it writes. Meanwhile others may see it empty, and if
it fails the old content is gone. The same goes for a file that is opened with `KISEKI_TRUNCATE`.

## What a call waits for

- If the node goes away, a call asks again for 30 seconds and then fails. The library connects again by
  itself, to the same node.
- If the tenant asks for more operations a second than [it may](../reference/cli.md#quota), everything
  that stores data waits for its turn, **for as long as that takes**: data would be lost if it gave up.
  Anything else fails with `EIO` after 30 seconds.
- In Python, Ctrl-C ends a call that waits on the main thread. After a `flush()` that was ended so nothing
  is lost, and it can be called again. A `close()` closes the file, and what was not stored may be lost:
  leaving a `with` waits again, so it can take a second Ctrl-C. A call that waits for another thread's
  `flush()` of the same file is ended when that is. If the program has a handler of its own for `SIGINT`
  that returns, the call raises `InterruptedError`. Handlers of other signals run once the call is over.
  In C a signal does what the program has said.

## What to connect with

| C: `KisekiOptions` | Python: `Client(…)` | Else | What |
|---|---|---|---|
| `address` | `address` (first) | needed | `host:9103` of a storage node, or several with commas: the first that answers is used |
| `ca_file`, `cert_file`, `key_file` | the same | `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | The cluster's CA, the tenant's certificate and its key. All three, or none for a cluster without TLS |
| `token_file` | the same | `KISEKI_TOKEN_FILE` | A file with a [token](fuse-mount.md#who-the-mount-is) that says who in the tenant this is. It is read again when it changes |
| `bucket` | the same | `default` | The bucket. All paths begin in it |
| `connections` | the same | 2 | Connections to the node, at most 32 |
| `cache_dir` | the same | `KISEKI_CACHE_DIR`, or no cache | Keeps what was read [on a local disk](client-cache.md), sealed |
| `cache_mode` | the same | `KISEKI_CACHE_MODE`, or what the tenant's policy says | `organic`, `pinned` or `bypass`. Any other word is an error |
| `cache_max_bytes` | the same | `KISEKI_CACHE_L2_MAX` | How much of it at most |
| `cache_pool_id` | the same | `KISEKI_CACHE_POOL_ID` | The pool that `kiseki-client stage` has made for this program |

- **A node takes 32 connections from one address.** Programs and mounts on one machine share them, and
  a mount takes 16. With more than a few programs on a machine, use one connection each, different nodes, or
  a mount for all.
- `open` fails with `EIO` if the cluster does not confirm that the tenant's key is there. If the key is
  destroyed later, or not confirmed for five minutes, all that the library holds of the tenant is
  dropped, and every call answers `EIO` and says why.
- With a cache directory the key of the cache is locked in memory and left out of core dumps. If the
  program may not lock memory (`ulimit -l`, 64 KiB are enough), `open` fails with `EPERM`.
- **A core dump of the program can contain** what it read and wrote, the names of files, the token, the
  certificate's key and the keys of its connections, with a cache directory or without. The library does
  not forbid it, as the [mount](client-cache.md) does for itself: that is for the program to decide
  (`ulimit -c 0`, or `prctl(PR_SET_DUMPABLE, 0)`). The same goes for other processes of the same user,
  which may read the program's memory if the system lets them, and for a swap that is not encrypted.
- The text of an error says why the cluster does not take the token, and why there is no new connection,
  such as a certificate that has expired. What harms nothing but the cache is only in the log of a mount,
  and a library has none: that the policy allows no cache, that no pool could be made or the staged one
  not be had, and that its disk fails or hangs. Then reads come from the cluster, and the cache's counters
  show it. Nor is it told that a new token or certificate cannot be read while the old one still holds.
- A process that was forked cannot use what its parent opened: each call fails at once and says so.
  Open it again in the child. In PyTorch make the `Client` in `worker_init_fn`, or at the first read.
- **A file of 4 GiB or more cannot be written**: `EFBIG`, and on a small node less than that, as
  [through a mount](fuse-mount.md#large-files). Write larger files over [S3](s3.md), in parts.
- The library keeps at most 64 MiB of a file that are not stored. The next write stores them first, and
  each time that something is stored **the server stores the whole file again**. So writing a
  file of some GiB takes many times its size in work. Write such files over S3.
- A [FIPS build](../secure/model.md#fips) of the library has the feature `fips` besides `ffi` or `python`.
  What keeps a program from starting there makes `open` fail here, with `EINVAL`.
- Paths are UTF-8. Symbolic links are followed inside the bucket. One that leads out of it is `EXDEV`.

## C

The header is `kiseki_client.h`, the library `libkiseki_client.so`. Both are in the client archive of a
release. To build it:

```bash
cargo build --release -p kiseki-client --features ffi --lib
cc my_program.c -Icrates/kiseki-client/include -Ltarget/release -lkiseki_client
```

```c
#include <kiseki_client.h>
#include <stdio.h>

int main(void) {
    KisekiOptions options = KISEKI_OPTIONS_INIT;
    options.address = "node1.example.org:9103";
    options.ca_file = "/etc/kiseki/ca.pem";
    options.cert_file = "/etc/kiseki/tenant.pem";
    options.key_file = "/etc/kiseki/tenant-key.pem";
    options.bucket = "training";

    KisekiHandle *bucket;
    KisekiFile *file;
    if (kiseki_open(&options, &bucket) != KISEKI_OK) goto failed;
    if (kiseki_file_open(bucket, "out/result", KISEKI_WRITE | KISEKI_CREATE, &file) != KISEKI_OK)
        goto failed;
    KisekiStatus wrote = kiseki_file_write(file, 0, (const uint8_t *)"42\n", 3);
    /* Here it turns out whether it is stored. */
    KisekiStatus stored = kiseki_file_close(file);
    if (wrote != KISEKI_OK || stored != KISEKI_OK) goto failed;
    kiseki_close(bucket);
    return 0;
failed:
    fprintf(stderr, "%s\n", kiseki_last_error());
    return 1;
}
```

| Function | What it does |
|---|---|
| `kiseki_open`, `kiseki_close` | Connects, and ends it. `kiseki_close` fails with `EBUSY` while files are open |
| `kiseki_read`, `kiseki_write` | A part of a file by its path, at an offset. `kiseki_write` makes the file if need be, stores, and does not shorten it |
| `kiseki_stat`, `kiseki_list` | What is at a path, and what is in a directory |
| `kiseki_mkdir`, `kiseki_rmdir`, `kiseki_unlink`, `kiseki_rename` | As the system calls |
| `kiseki_file_open`, `kiseki_file_read`, `kiseki_file_write`, `kiseki_file_truncate`, `kiseki_file_stat`, `kiseki_fsync`, `kiseki_file_close` | An open file |
| `kiseki_stage`, `kiseki_release` | Fetches a dataset into the cache directory, and gives it up. The tenant has to [allow staging](client-cache.md#staging) |
| `kiseki_cache_stats` | How many reads came from the cache |
| `kiseki_last_errno`, `kiseki_last_error` | Why the last call of this thread that failed did: an errno, and a text |

Any number of threads may use one handle and one file. What closes or frees something has to be the last
that uses it. The [header](https://github.com/witlox/kiseki/blob/main/crates/kiseki-client/include/kiseki_client.h)
says more, and has small C++ classes, `kiseki::Client` and `kiseki::File`, that throw.

**A bug in the library ends the program.** Every failure that can be foreseen is a status. What
cannot, such as a broken assumption in the library or no memory left, calls `abort()`.

Up to version 2027.60 `kiseki_open` took a single address, and nothing but the cache's counters worked.
A program for that has to be changed: `kiseki_open` takes `KisekiOptions`, `kiseki_write` an offset and no
`bytes_written`, and `kiseki_stat` a `KisekiStat`.

## Python

The module is for Python 3.9 and later. It is not in a release, and there is no package for it. Build it
and put it where Python finds it:

```bash
cargo build --release -p kiseki-client --features python --lib
cp target/release/libkiseki_client.so "$(python3 -c 'import site; print(site.getusersitepackages())')/kiseki.so"
```

```python
import kiseki

with kiseki.Client("node1.example.org:9103", bucket="training",
                   ca_file="/etc/kiseki/ca.pem", cert_file="/etc/kiseki/tenant.pem",
                   key_file="/etc/kiseki/tenant-key.pem") as bucket:
    for name in bucket.listdir("images"):
        data = bucket.read(f"images/{name}")
    with bucket.open("out/result", "wb") as f:
        f.write(b"42\n")
    # It is stored here, or there was an exception.
```

| Method of `Client` | What it does |
|---|---|
| `read(path, offset=0, size=None)` | Bytes of a file |
| `write(path, data, offset=None)` | Cuts the file, makes `data` its content and stores it ([not safe to replace a file](#when-data-is-stored)). With an offset it writes there and leaves the rest |
| `open(path, mode="rb")` | A `kiseki.File`. The modes are those of Python's `open`, all with `b` |
| `stat(path)` | `size`, `kind` (`"file"`, `"directory"`, `"symlink"`), `mode`, `links`, `modified`, `id`, `version` |
| `listdir(path="/")`, `mkdir`, `rmdir`, `unlink`, `rename(old, new)` | As in `os` |
| `stage(path, timeout=None)`, `release(path)` | Fetches a dataset into the cache directory, and gives it up |
| `cache_stats()` | `l2_hits`, `misses`, `bypasses`, `l2_bytes`, `wipes` |
| `close()` | Ends the connection. `with` does it, too |

- `kiseki.File` is an `io.RawIOBase`, with `pread(size, offset)` and `pwrite(data, offset)` for several
  threads. Use `with`: of a file that is only forgotten, nobody hears that it was not stored.
- It has no buffer. For many small reads put an `io.BufferedReader` around it, and to read text an
  `io.TextIOWrapper`. To write many small pieces use `f.buffered()`, and for text
  `io.TextIOWrapper(f.buffered())`: their `flush()` stores.
- **`flush()` of an `io.BufferedWriter` of your own stores nothing.** Python does not pass it on. Call
  `f.flush()` of the `kiseki.File` after it, or `close()` the writer:

  ```python
  f = bucket.open("log", "ab")
  w = io.BufferedWriter(f)
  w.write(b"line\n")
  w.flush()   # It is in the library, and not stored.
  f.flush()   # Now it is stored.
  ```
- What fails is an `OSError` with an `errno`, so a path that is not there is a `FileNotFoundError` and
  a missing right a `PermissionError`.
- Other threads of Python run while a call waits.

Not there any more are `declare_workflow` and `end_workflow`, of which no server heard, and `wipe`,
`cache_mode`, `stage_status` and `release_all`. `cache_l2_max` is `cache_max_bytes` now.
