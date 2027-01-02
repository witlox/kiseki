/* What a C program does with the library. tests/c_library.rs compiles and runs it. */
#include "kiseki_client.h"

#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *address, *dir;

/* What was expected, what came, and where. */
static void failed(int line, const char *what) {
    printf("line %d: %s: last error %d, %s\n", line, what, kiseki_last_errno(),
           kiseki_last_error());
    exit(1);
}
#define CHECK(what) do { if (!(what)) failed(__LINE__, #what); } while (0)
#define OK(call) do { if ((call) != KISEKI_OK) failed(__LINE__, #call); } while (0)
/* It fails with this status, this errno and these words. */
#define FAILS(call, status, no, words)                                                         \
    do {                                                                                       \
        KisekiStatus status_ = (call);                                                         \
        if (status_ != (status) || kiseki_last_errno() != (no) ||                              \
            !strstr(kiseki_last_error(), (words)))                                             \
            failed(__LINE__, #call);                                                           \
    } while (0)

static char *in_dir(const char *name) {
    char *path = malloc(strlen(dir) + strlen(name) + 2);
    sprintf(path, "%s/%s", dir, name);
    return path;
}

static KisekiStatus open_as(const char *who, const char *cert, const char *key,
                            KisekiHandle **handle) {
    KisekiOptions options = KISEKI_OPTIONS_INIT;
    options.address = address;
    options.ca_file = in_dir("ca");
    options.cert_file = in_dir(cert);
    options.key_file = in_dir(key);
    options.token_file = who ? in_dir(who) : NULL;
    options.bucket = "data";
    return kiseki_open(&options, handle);
}

static void files(KisekiHandle *h) {
    uint8_t buf[64];
    uint64_t got = 99;
    KisekiStat stat = KISEKI_STAT_INIT;

    /* Stored when it returns, and read over the end. */
    OK(kiseki_write(h, "f", 0, (const uint8_t *)"hello", 5));
    OK(kiseki_read(h, "/f", 1, buf, sizeof buf, &got));
    CHECK(got == 4 && !memcmp(buf, "ello", 4));
    OK(kiseki_read(h, "f", 5, buf, sizeof buf, &got));
    CHECK(got == 0);
    OK(kiseki_read(h, "f", 0, NULL, 0, &got));
    OK(kiseki_write(h, "f", 1, (const uint8_t *)"E", 1));
    OK(kiseki_read(h, "f", 0, buf, sizeof buf, &got));
    CHECK(got == 5 && !memcmp(buf, "hEllo", 5));
    OK(kiseki_stat(h, "f", &stat));
    CHECK(stat.size == 5 && stat.kind == KISEKI_KIND_FILE && stat.links == 1);
    CHECK(stat.modified_sec > 1700000000 && stat.struct_size == sizeof stat);

    /* What is not there. */
    FAILS(kiseki_read(h, "none", 0, buf, 1, &got), KISEKI_NOT_FOUND, ENOENT, "none");
    CHECK(got == 0);
    FAILS(kiseki_stat(h, "none/f", &stat), KISEKI_NOT_FOUND, ENOENT, "none/f");
    FAILS(kiseki_unlink(h, "none"), KISEKI_NOT_FOUND, ENOENT, "none");

    /* Directories. */
    OK(kiseki_mkdir(h, "d"));
    FAILS(kiseki_mkdir(h, "d"), KISEKI_IO_ERROR, EEXIST, "exists");
    OK(kiseki_rename(h, "f", "d/g"));
    FAILS(kiseki_rmdir(h, "d"), KISEKI_IO_ERROR, ENOTEMPTY, "not empty");
    KisekiList *list = NULL;
    uint32_t kind = 0;
    OK(kiseki_list(h, "/", &list));
    const char *name = kiseki_list_next(list, &kind);
    CHECK(name && !strcmp(name, "d") && kind == KISEKI_KIND_DIRECTORY);
    CHECK(!kiseki_list_next(list, &kind) && !kiseki_list_next(list, NULL));
    kiseki_list_free(list);
    FAILS(kiseki_list(h, "d/g", &list), KISEKI_IO_ERROR, ENOTDIR, "directory");
    CHECK(list == NULL);
    OK(kiseki_unlink(h, "d/g"));
    OK(kiseki_rmdir(h, "d"));

    /* An open file sees what it wrote. */
    KisekiFile *file = NULL;
    OK(kiseki_file_open(h, "o", KISEKI_READ | KISEKI_WRITE | KISEKI_CREATE | KISEKI_EXCLUSIVE,
                        &file));
    OK(kiseki_file_write(file, 0, (const uint8_t *)"open", 4));
    OK(kiseki_file_read(file, 2, buf, sizeof buf, &got));
    CHECK(got == 2 && !memcmp(buf, "en", 2));
    OK(kiseki_fsync(file));
    OK(kiseki_read(h, "o", 0, buf, sizeof buf, &got));
    CHECK(got == 4);
    OK(kiseki_file_truncate(file, 1));
    OK(kiseki_file_stat(file, &stat));
    CHECK(stat.size == 1);
    FAILS(kiseki_close(h), KISEKI_IO_ERROR, EBUSY, "1 files are open");
    OK(kiseki_file_close(file));
    FAILS(kiseki_file_open(h, "o", KISEKI_WRITE | KISEKI_EXCLUSIVE, &file), KISEKI_IO_ERROR,
          EEXIST, "exists");
    CHECK(file == NULL);
}

/* Whatever a program gets wrong that can be found out. */
static void mistakes(KisekiHandle *h) {
    uint8_t buf[4];
    uint64_t got;
    KisekiFile *file;
    KisekiStat unset;
    KisekiOptions options = KISEKI_OPTIONS_INIT;
    KisekiHandle *none = (KisekiHandle *)&options;

    FAILS(kiseki_open(NULL, &none), KISEKI_INVALID_ARG, EINVAL, "NULL");
    CHECK(none == NULL);
    FAILS(kiseki_open(&options, NULL), KISEKI_INVALID_ARG, EINVAL, "handle_out");
    FAILS(kiseki_open(&options, &none), KISEKI_INVALID_ARG, EINVAL, "address");
    options.address = "node-without-a-port";
    FAILS(kiseki_open(&options, &none), KISEKI_INVALID_ARG, EINVAL, "HOST:PORT");
    options.address = address;
    options.cache_dir = dir;
    options.cache_mode = "orgnic";
    FAILS(kiseki_open(&options, &none), KISEKI_INVALID_ARG, EINVAL, "unknown");
    /* A program for a later library, with an option that this one does not have. */
    struct { KisekiOptions now; uint64_t later; } newer = { KISEKI_OPTIONS_INIT, 1 };
    newer.now.struct_size = sizeof newer;
    newer.now.address = "node-without-a-port";
    FAILS(kiseki_open(&newer.now, &none), KISEKI_INVALID_ARG, EINVAL, "does not know");
    newer.later = 0;
    FAILS(kiseki_open(&newer.now, &none), KISEKI_INVALID_ARG, EINVAL, "HOST:PORT");

    FAILS(kiseki_close(NULL), KISEKI_INVALID_ARG, EINVAL, "NULL");
    FAILS(kiseki_read(h, NULL, 0, buf, 4, &got), KISEKI_INVALID_ARG, EINVAL, "path");
    FAILS(kiseki_read(h, "f", 0, NULL, 4, &got), KISEKI_INVALID_ARG, EINVAL, "buf");
    FAILS(kiseki_read(h, "f", 0, buf, 4, NULL), KISEKI_INVALID_ARG, EINVAL, "bytes_read");
    FAILS(kiseki_read(h, "f", 0, buf, UINT64_MAX, &got), KISEKI_INVALID_ARG, EINVAL, "long");
    FAILS(kiseki_write(h, "f", 0, NULL, 4), KISEKI_INVALID_ARG, EINVAL, "data");
    FAILS(kiseki_stat(h, "\xff", &unset), KISEKI_INVALID_ARG, EINVAL, "KISEKI_STAT_INIT");
    FAILS(kiseki_unlink(h, "\xff"), KISEKI_INVALID_ARG, EILSEQ, "UTF-8");
    FAILS(kiseki_file_open(h, "f", 64, &file), KISEKI_INVALID_ARG, EINVAL, "flags");
    FAILS(kiseki_file_close(NULL), KISEKI_INVALID_ARG, EINVAL, "NULL");
    kiseki_list_free(NULL);
    CHECK(!kiseki_list_next(NULL, NULL));
}

static KisekiHandle *shared;

static void *one_thread(void *arg) {
    char name[16];
    uint8_t mine[3000], buf[3000];
    uint64_t got;
    int n = *(int *)arg;
    sprintf(name, "thread-%d", n);
    memset(mine, n + 1, sizeof mine);
    for (int i = 0; i < 20; i++) {
        OK(kiseki_write(shared, name, 0, mine, sizeof mine));
        OK(kiseki_read(shared, name, 0, buf, sizeof buf, &got));
        CHECK(got == sizeof buf && !memcmp(mine, buf, sizeof buf));
        /* The last error is this thread's. */
        FAILS(kiseki_read(shared, name + 7, 0, buf, 1, &got), KISEKI_NOT_FOUND, ENOENT, name + 7);
    }
    OK(kiseki_unlink(shared, name));
    return NULL;
}

static void threads(KisekiHandle *h) {
    pthread_t all[8];
    int n[8];
    shared = h;
    for (int i = 0; i < 8; i++) {
        n[i] = i;
        CHECK(!pthread_create(&all[i], NULL, one_thread, &n[i]));
    }
    for (int i = 0; i < 8; i++) pthread_join(all[i], NULL);
}

/* A child is told, and does not wait for ever. */
static void forked(KisekiHandle *h) {
    fflush(stdout);
    pid_t child = fork();
    if (!child) {
        KisekiStat stat = KISEKI_STAT_INIT;
        FAILS(kiseki_stat(h, "/", &stat), KISEKI_INVALID_ARG, EINVAL, "fork");
        KisekiCacheStats stats;
        FAILS(kiseki_cache_stats(h, &stats), KISEKI_INVALID_ARG, EINVAL, "fork");
        KisekiHandle *own;
        OK(open_as("alice", "cert", "key", &own));
        OK(kiseki_stat(own, "/", &stat));
        OK(kiseki_close(own));
        exit(0);
    }
    int ended;
    CHECK(waitpid(child, &ended, 0) == child && ended == 0);
}

static void others(KisekiHandle *alice) {
    KisekiHandle *h;
    uint8_t buf[9];
    uint64_t got;
    KisekiStat stat = KISEKI_STAT_INIT;

    /* A certificate that another CA signed. */
    FAILS(open_as("alice", "wrong-cert", "wrong-key", &h), KISEKI_NOT_CONNECTED, ENOTCONN,
          "cannot connect");
    CHECK(h == NULL);
    /* None at all. */
    KisekiOptions plain = KISEKI_OPTIONS_INIT;
    plain.address = address;
    FAILS(kiseki_open(&plain, &h), KISEKI_NOT_CONNECTED, kiseki_last_errno(), "no certificate");
    /* A token that says nobody that the tenant knows. */
    FAILS(open_as("nobody", "cert", "key", &h), KISEKI_PERMISSION, EACCES, "");

    /* Bob, who has no right to what Alice made. */
    OK(kiseki_write(alice, "hers", 0, (const uint8_t *)"private", 7));
    OK(open_as("bob", "cert", "key", &h));
    OK(kiseki_stat(h, "hers", &stat));
    FAILS(kiseki_read(h, "hers", 0, buf, 9, &got), KISEKI_PERMISSION, EACCES, "hers");
    FAILS(kiseki_write(h, "hers", 0, buf, 1), KISEKI_PERMISSION, EACCES, "hers");
    FAILS(kiseki_unlink(h, "hers"), KISEKI_PERMISSION, kiseki_last_errno(), "hers");
    CHECK(got == 0);
    OK(kiseki_close(h));
    OK(kiseki_read(alice, "hers", 0, buf, 9, &got));
    CHECK(got == 7);

    /* Another tenant, whose certificate the cluster signed. */
    OK(open_as(NULL, "other-cert", "other-key", &h));
    KisekiStatus status = kiseki_read(h, "hers", 0, buf, 9, &got);
    CHECK(status == KISEKI_NOT_FOUND || status == KISEKI_PERMISSION);
    CHECK(got == 0 && !strstr(kiseki_last_error(), "private"));
    CHECK(kiseki_write(h, "theirs", 0, buf, 1) != KISEKI_OK);
    OK(kiseki_close(h));
    OK(kiseki_unlink(alice, "hers"));
}

static void staged(KisekiHandle *alice) {
    KisekiOptions options = KISEKI_OPTIONS_INIT;
    KisekiHandle *h;
    KisekiCacheStats stats;
    uint8_t buf[5];
    uint64_t got;
    FAILS(kiseki_stage(alice, "set", 0), KISEKI_INVALID_ARG, EINVAL, "cache directory");
    OK(kiseki_cache_stats(alice, &stats));
    CHECK(stats.misses == 0);

    options.address = address;
    options.ca_file = in_dir("ca");
    options.cert_file = in_dir("cert");
    options.key_file = in_dir("key");
    options.token_file = in_dir("alice");
    options.bucket = "data";
    options.cache_dir = in_dir("cache");
    options.cache_mode = "pinned";
    CHECK(!mkdir(options.cache_dir, 0700));
    OK(kiseki_open(&options, &h));
    /* The program's own core dumps and debuggers are its own affair. */
    CHECK(prctl(PR_GET_DUMPABLE) == 1);
    OK(kiseki_mkdir(h, "set"));
    OK(kiseki_write(h, "set/a", 0, (const uint8_t *)"stage", 5));
    FAILS(kiseki_stage(h, "nothing", 9), KISEKI_NOT_FOUND, ENOENT, "nothing");
    OK(kiseki_stage(h, "set", 60));
    OK(kiseki_read(h, "set/a", 0, buf, 5, &got));
    CHECK(got == 5 && !memcmp(buf, "stage", 5));
    OK(kiseki_cache_stats(h, &stats));
    CHECK(stats.l2_hits == 1 && stats.l2_bytes >= 5);
    OK(kiseki_release(h, "set"));
    FAILS(kiseki_release(h, "set"), KISEKI_NOT_FOUND, ENOENT, "nothing was staged");
    OK(kiseki_close(h));
}

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
static int writing;

/* Writes until it is told that something is not stored. */
static void *until_it_fails(void *arg) {
    const uint64_t size = 8 << 20;
    uint8_t *data = calloc(1, size);
    char name[16];
    sprintf(name, "busy-%d", *(int *)arg);
    OK(kiseki_write(shared, name, 0, data, size));
    pthread_mutex_lock(&lock);
    writing++;
    pthread_cond_signal(&changed);
    pthread_mutex_unlock(&lock);
    KisekiStatus status;
    while ((status = kiseki_write(shared, name, 0, data, size)) == KISEKI_OK) {}
    CHECK(status == KISEKI_IO_ERROR && kiseki_last_errno() == EIO);
    free(data);
    return NULL;
}

/* The node goes away after a write was taken and before it is stored, and while others are on
 * their way. This program has done nothing about SIGPIPE. */
static void cut(KisekiHandle *h) {
    char line[8];
    KisekiFile *file;
    pthread_t all[4];
    int n[4];
    OK(kiseki_file_open(h, "late", KISEKI_WRITE | KISEKI_CREATE, &file));
    OK(kiseki_file_write(file, 0, (const uint8_t *)"never stored", 12));
    shared = h;
    for (int i = 0; i < 4; i++) {
        n[i] = i;
        CHECK(!pthread_create(&all[i], NULL, until_it_fails, &n[i]));
    }
    pthread_mutex_lock(&lock);
    while (writing < 4) pthread_cond_wait(&changed, &lock);
    pthread_mutex_unlock(&lock);
    printf("cut\n");
    fflush(stdout);
    CHECK(fgets(line, sizeof line, stdin));
    FAILS(kiseki_fsync(file), KISEKI_IO_ERROR, EIO, "may be stored");
    FAILS(kiseki_file_close(file), KISEKI_IO_ERROR, EIO, "may be stored");
    for (int i = 0; i < 4; i++) pthread_join(all[i], NULL);
}

int main(int argc, char **argv) {
    KisekiHandle *h;
    if (argc != 3) return 2;
    address = argv[1];
    dir = argv[2];
    CHECK(kiseki_last_errno() == 0 && !*kiseki_last_error());
    OK(open_as("alice", "cert", "key", &h));
    mistakes(h);
    files(h);
    threads(h);
    forked(h);
    others(h);
    staged(h);
    cut(h);
    OK(kiseki_close(h));
    struct sigaction now;
    CHECK(!sigaction(SIGPIPE, NULL, &now) && now.sa_handler == SIG_DFL);
    printf("done\n");
    return 0;
}
