/* The Kiseki client library: the files of a bucket, without a mount.
 *
 * Linux only. Build: cargo build --release -p kiseki-client --features ffi --lib
 * Link:  cc program.c -I crates/kiseki-client/include -L target/release -lkiseki_client
 *
 * WHEN DATA IS STORED. kiseki_file_write() takes data and does not say that it is stored. What was
 * written is stored once kiseki_fsync() or kiseki_file_close() returns KISEKI_OK. Count on nothing
 * before that. If one of them fails, what was written since the last one that did not may be stored,
 * in whole or in part, or not at all: the answer of a server can be lost, too. Every later write by
 * this file fails. Open the file again, and look before you write that again: whoever appends would
 * otherwise have it twice. kiseki_write() stores before it returns KISEKI_OK.
 *
 * ONE WRITER APPENDS. Two programs that append to one file at once overwrite each other, as on two
 * mounts, and no call fails. Let each write a file of its own, or one of them write for all. They may
 * write different parts of one file, and may append one after the other if each calls kiseki_fsync()
 * before the other one writes.
 *
 * WHAT WAITS. If the node goes away a call asks again for 30 seconds, and then fails. If the tenant
 * asks for more operations a second than it may, whatever stores data waits for its turn instead, for
 * as long as that takes: kiseki_fsync(), kiseki_file_close(), kiseki_write(), and a
 * kiseki_file_write() that has to store first.
 *
 * ERRORS. A function that returns a KisekiStatus did what it says only if it returned KISEKI_OK.
 * kiseki_last_errno() and kiseki_last_error() then say more.
 *
 * THREADS. Any number of threads may use one handle and one file at the same time. What ends
 * something is the exception: kiseki_close(), kiseki_file_close() and kiseki_list_free() are the
 * last call for what they are given, and no other thread may use it at the same time. A list is for
 * one thread. Calls block, and none may be made in a signal handler.
 *
 * FORK. A handle and its files do not work in a child process: every call says KISEKI_INVALID_ARG
 * there. Open a handle in the child.
 *
 * SIGNALS. The library's threads take none of the program's signals, and a server that goes away
 * raises no SIGPIPE in the program.
 *
 * WHAT ENDS THE PROGRAM. Every failure that can be foreseen is a status. A bug in the library, or
 * no memory left, ends the program with abort(), and nothing that was not stored survives that.
 * Pointers that are not NULL and point to nothing cannot be found out.
 */

#ifndef KISEKI_CLIENT_H
#define KISEKI_CLIENT_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* A bucket, as the holder of one certificate and token has it. */
typedef struct KisekiHandle KisekiHandle;
/* A file that is open. */
typedef struct KisekiFile KisekiFile;
/* The names in a directory. */
typedef struct KisekiList KisekiList;

typedef enum {
    KISEKI_OK              = 0,
    KISEKI_NOT_FOUND       = 1, /* ENOENT */
    KISEKI_PERMISSION      = 2, /* EACCES, EPERM, EROFS */
    KISEKI_IO_ERROR        = 3, /* every other errno */
    KISEKI_INVALID_ARG     = 4, /* EINVAL, EBADF, EILSEQ, ENAMETOOLONG */
    KISEKI_NOT_CONNECTED   = 5, /* ENOTCONN, ECONNREFUSED and the like: kiseki_open() only */
    KISEKI_TIMED_OUT       = 6, /* ETIMEDOUT */
} KisekiStatus;

/* Why the last call of this thread that failed did: an errno, and a text in English. A call that
 * succeeds changes neither. The text is valid until the next call of this thread that fails. */
int32_t kiseki_last_errno(void);
const char *kiseki_last_error(void);

/* How to connect. Start with KISEKI_OPTIONS_INIT and set what you need: NULL and 0 mean that it is
 * not given. Then the environment variable counts that `kiseki-client mount` reads, if there is
 * one. */
typedef struct {
    uint64_t struct_size;
    const char *address;       /* "node1:9103", or several with commas: the first that answers */
    const char *ca_file;       /* the cluster's CA, PEM              (KISEKI_CA_PATH) */
    const char *cert_file;     /* the tenant's certificate, PEM      (KISEKI_CERT_PATH) */
    const char *key_file;      /* its key, PEM                       (KISEKI_KEY_PATH) */
    const char *token_file;    /* who in the tenant this is, a JWT   (KISEKI_TOKEN_FILE) */
    const char *bucket;        /* or "default" */
    uint64_t connections;      /* or 2. A node takes 32 in all from one address */
    const char *cache_dir;     /* keep what was read there, sealed   (KISEKI_CACHE_DIR) */
    const char *cache_mode;    /* "organic", "pinned" or "bypass"    (KISEKI_CACHE_MODE) */
    uint64_t cache_max_bytes;  /* at most so much of it              (KISEKI_CACHE_L2_MAX) */
    const char *cache_pool_id; /* what `kiseki-client stage` printed (KISEKI_CACHE_POOL_ID) */
} KisekiOptions;
#define KISEKI_OPTIONS_INIT { sizeof(KisekiOptions), 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }

#define KISEKI_KIND_FILE      1u
#define KISEKI_KIND_DIRECTORY 2u
#define KISEKI_KIND_SYMLINK   3u

/* What is known of a file. Start with KISEKI_STAT_INIT. */
typedef struct {
    uint64_t struct_size;
    uint64_t size;
    uint64_t id;            /* the same for as long as the file lives, under every name */
    uint64_t version;       /* another number for each content that was stored */
    int64_t  modified_sec;  /* when that was, since 1970 */
    uint32_t modified_nsec;
    uint32_t kind;          /* KISEKI_KIND_* */
    uint32_t mode;          /* permission bits, as on a mount */
    uint32_t links;
} KisekiStat;
#define KISEKI_STAT_INIT { sizeof(KisekiStat), 0, 0, 0, 0, 0, 0, 0, 0 }

/* What the cache did since kiseki_open(). Without a cache directory all of it is 0. This library
 * keeps nothing in memory for later reads, so l1_hits, l1_bytes, meta_hits and meta_misses are
 * always 0. So is errors: a part that cannot be read from the disk is a miss. */
typedef struct {
    uint64_t l1_hits;
    uint64_t l2_hits;       /* parts of reads that came from the cache directory */
    uint64_t misses;        /* parts of reads that came from the cluster */
    uint64_t bypasses;      /* reads that could not use the cache */
    uint64_t errors;
    uint64_t l1_bytes;
    uint64_t l2_bytes;      /* how much is in the directory now */
    uint64_t meta_hits;
    uint64_t meta_misses;
    uint64_t wipes;         /* how often all of it was dropped */
} KisekiCacheStats;

/* Connects, and frees with kiseki_close(). It fails if no node takes the certificate, and with
 * EIO if the cluster does not confirm that the tenant's key is there.
 *
 * With a cache directory the key of the cache is locked in memory and left out of core dumps. If the
 * program may not lock memory (ulimit -l) it fails with EPERM. The library changes nothing else of
 * the program: a core dump of it can contain what it read and wrote, the names of files, the token,
 * the certificate's key and the keys of the connections, with a cache directory or without. */
KisekiStatus kiseki_open(const KisekiOptions *options, KisekiHandle **handle_out);

/* Ends the connection. KISEKI_IO_ERROR with EBUSY: files are open, and the handle still works. */
KisekiStatus kiseki_close(KisekiHandle *handle);

/* PATHS are UTF-8 and begin at the bucket, with or without a '/' in front. Symbolic links are
 * followed as on a mount. One that leads out of the bucket is EXDEV. */

/* Reads up to buf_len bytes from offset on. bytes_read is less than buf_len only where the file
 * ends, and 0 behind its end. */
KisekiStatus kiseki_read(KisekiHandle *handle, const char *path, uint64_t offset,
                         uint8_t *buf, uint64_t buf_len, uint64_t *bytes_read);

/* Writes all of data at offset, and stores it. Makes the file if it is not there. What the file has
 * before and after that stays: it is not cut. If it fails, some of data may be stored. To replace a
 * file so that nobody sees half of it, write another name and kiseki_rename() it. */
KisekiStatus kiseki_write(KisekiHandle *handle, const char *path, uint64_t offset,
                          const uint8_t *data, uint64_t data_len);

KisekiStatus kiseki_stat(KisekiHandle *handle, const char *path, KisekiStat *stat_out);

/* KisekiList *list;
 * uint32_t kind;
 * if (kiseki_list(handle, "/", &list) == KISEKI_OK) {
 *     for (const char *name; (name = kiseki_list_next(list, &kind)) != NULL;) ...
 *     kiseki_list_free(list);
 * }
 * A name is valid until the list is freed. "." and ".." are not in it. kind_out may be NULL. */
KisekiStatus kiseki_list(KisekiHandle *handle, const char *path, KisekiList **list_out);
const char *kiseki_list_next(KisekiList *list, uint32_t *kind_out);
void kiseki_list_free(KisekiList *list);

/* As mkdir(2), rmdir(2), unlink(2) and rename(2). They are stored when they return KISEKI_OK. What
 * is new gets the rights that its directory hands down. */
KisekiStatus kiseki_mkdir(KisekiHandle *handle, const char *path);
KisekiStatus kiseki_rmdir(KisekiHandle *handle, const char *path);
KisekiStatus kiseki_unlink(KisekiHandle *handle, const char *path);
KisekiStatus kiseki_rename(KisekiHandle *handle, const char *from, const char *to);

/* A FILE THAT IS OPEN. At least one of READ and WRITE. The others need WRITE. */
#define KISEKI_READ      1u
#define KISEKI_WRITE     2u
#define KISEKI_CREATE    4u  /* make it if it is not there */
#define KISEKI_EXCLUSIVE 8u  /* make it, and fail with EEXIST if it is there */
#define KISEKI_TRUNCATE  16u /* cut it to nothing, at once: the old content is gone if what follows fails */
#define KISEKI_APPEND    32u /* every write goes to the end, whatever its offset says: see ONE WRITER APPENDS */

KisekiStatus kiseki_file_open(KisekiHandle *handle, const char *path, uint32_t flags,
                              KisekiFile **file_out);

/* As kiseki_read(). It sees what was written to the same file by this handle, stored or not, and
 * what was stored by others. */
KisekiStatus kiseki_file_read(KisekiFile *file, uint64_t offset, uint8_t *buf, uint64_t buf_len,
                              uint64_t *bytes_read);

/* Takes all of data. It is NOT stored yet: see WHEN DATA IS STORED. Up to 64 MiB of a file wait in
 * memory; a write that goes beyond that stores them first. */
KisekiStatus kiseki_file_write(KisekiFile *file, uint64_t offset, const uint8_t *data,
                               uint64_t data_len);

/* As ftruncate(2). */
KisekiStatus kiseki_file_truncate(KisekiFile *file, uint64_t size);
KisekiStatus kiseki_file_stat(KisekiFile *file, KisekiStat *stat_out);

/* KISEKI_OK: all that was written to the file by this handle is stored on the cluster's disks. */
KisekiStatus kiseki_fsync(KisekiFile *file);

/* The same, and closes the file. CHECK WHAT IT RETURNS. The file is closed also if it fails. */
KisekiStatus kiseki_file_close(KisekiFile *file);

/* Fetches a file, or all that is below a directory, into the cache directory, where it stays until
 * it is released or the handle is closed. The tenant has to allow staging (EACCES otherwise).
 * timeout_secs 0: as long as it takes. If it fails, nothing of it stays. */
KisekiStatus kiseki_stage(KisekiHandle *handle, const char *path, uint32_t timeout_secs);

/* Gives up what was staged with the same path. */
KisekiStatus kiseki_release(KisekiHandle *handle, const char *path);

KisekiStatus kiseki_cache_stats(KisekiHandle *handle, KisekiCacheStats *stats_out);

#ifdef __cplusplus
} /* extern "C" */

#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

/* The same for C++11. What fails throws an Error. */
namespace kiseki {

class Error : public std::runtime_error {
public:
    KisekiStatus status;
    int error; /* an errno */
    explicit Error(KisekiStatus s)
        : std::runtime_error(kiseki_last_error()), status(s), error(kiseki_last_errno()) {}
};

inline void check(KisekiStatus status) {
    if (status != KISEKI_OK) throw Error(status);
}

/* A file that is open. Call close(), which throws if what was written is not stored. The
 * destructor closes, too, and cannot tell. */
class File {
    KisekiFile *file_ = nullptr;
    friend class Client;
    explicit File(KisekiFile *file) : file_(file) {}
public:
    File(File &&o) noexcept : file_(o.file_) { o.file_ = nullptr; }
    File &operator=(File &&o) noexcept { std::swap(file_, o.file_); return *this; }
    File(const File &) = delete;
    File &operator=(const File &) = delete;
    ~File() { if (file_) kiseki_file_close(file_); }

    uint64_t read(uint64_t offset, void *buf, uint64_t len) {
        uint64_t got = 0;
        check(kiseki_file_read(file_, offset, static_cast<uint8_t *>(buf), len, &got));
        return got;
    }
    void write(uint64_t offset, const void *data, uint64_t len) {
        check(kiseki_file_write(file_, offset, static_cast<const uint8_t *>(data), len));
    }
    void truncate(uint64_t size) { check(kiseki_file_truncate(file_, size)); }
    void fsync() { check(kiseki_fsync(file_)); }
    KisekiStat stat() {
        KisekiStat stat = KISEKI_STAT_INIT;
        check(kiseki_file_stat(file_, &stat));
        return stat;
    }
    void close() {
        KisekiFile *file = file_;
        file_ = nullptr;
        if (file) check(kiseki_file_close(file));
    }
};

/* Its files have to be closed before it is. */
class Client {
    KisekiHandle *handle_ = nullptr;
public:
    explicit Client(const KisekiOptions &options) { check(kiseki_open(&options, &handle_)); }
    Client(Client &&o) noexcept : handle_(o.handle_) { o.handle_ = nullptr; }
    Client &operator=(Client &&o) noexcept { std::swap(handle_, o.handle_); return *this; }
    Client(const Client &) = delete;
    Client &operator=(const Client &) = delete;
    ~Client() { if (handle_) kiseki_close(handle_); }

    /* Up to len bytes: fewer where the file ends. */
    std::vector<uint8_t> read(const std::string &path, uint64_t offset, uint64_t len) {
        std::vector<uint8_t> buf(len);
        uint64_t got = 0;
        check(kiseki_read(handle_, path.c_str(), offset, buf.data(), len, &got));
        buf.resize(got);
        return buf;
    }
    /* Stored when it returns. */
    void write(const std::string &path, uint64_t offset, const void *data, uint64_t len) {
        check(kiseki_write(handle_, path.c_str(), offset, static_cast<const uint8_t *>(data), len));
    }
    File open(const std::string &path, uint32_t flags) {
        KisekiFile *file = nullptr;
        check(kiseki_file_open(handle_, path.c_str(), flags, &file));
        return File(file);
    }
    KisekiStat stat(const std::string &path) {
        KisekiStat stat = KISEKI_STAT_INIT;
        check(kiseki_stat(handle_, path.c_str(), &stat));
        return stat;
    }
    /* Names, each with its KISEKI_KIND_*. */
    std::vector<std::pair<std::string, uint32_t>> list(const std::string &path) {
        struct Free {
            KisekiList *list = nullptr;
            ~Free() { kiseki_list_free(list); }
        } all;
        check(kiseki_list(handle_, path.c_str(), &all.list));
        std::vector<std::pair<std::string, uint32_t>> names;
        uint32_t kind = 0;
        while (const char *name = kiseki_list_next(all.list, &kind)) names.emplace_back(name, kind);
        return names;
    }
    void mkdir(const std::string &path) { check(kiseki_mkdir(handle_, path.c_str())); }
    void rmdir(const std::string &path) { check(kiseki_rmdir(handle_, path.c_str())); }
    void unlink(const std::string &path) { check(kiseki_unlink(handle_, path.c_str())); }
    void rename(const std::string &from, const std::string &to) {
        check(kiseki_rename(handle_, from.c_str(), to.c_str()));
    }
    void stage(const std::string &path, uint32_t timeout_secs = 0) {
        check(kiseki_stage(handle_, path.c_str(), timeout_secs));
    }
    void release(const std::string &path) { check(kiseki_release(handle_, path.c_str())); }
    KisekiCacheStats cache_stats() {
        KisekiCacheStats stats = {};
        check(kiseki_cache_stats(handle_, &stats));
        return stats;
    }
};

} /* namespace kiseki */
#endif /* __cplusplus */

#endif /* KISEKI_CLIENT_H */
