"""What a Python program does with the library. tests/python_library.rs runs it."""

import contextlib
import errno
import io
import json
import os
import pickle
import resource
import signal
import sys
import threading
import time

import kiseki

ADDRESS, DIR = sys.argv[1:]


def client(who="alice", cert="", **more):
    files = {
        "ca_file": f"{DIR}/ca",
        "cert_file": f"{DIR}/{cert}cert",
        "key_file": f"{DIR}/{cert}key",
    }
    if who:
        files["token_file"] = f"{DIR}/{who}"
    return kiseki.Client(ADDRESS, bucket="data", **files, **more)


@contextlib.contextmanager
def fails(kind, no=None, words=""):
    try:
        yield
    except kind as e:
        assert no is None or e.errno == no, repr(e)
        assert words in str(e), repr(e)
    else:
        raise AssertionError(f"no {kind.__name__}")


def files(c):
    c.write("f", b"hello")
    assert c.read("/f") == b"hello"
    assert c.read("f", 1, 3) == b"ell"
    assert c.read("f", 3, 99) == b"lo"
    assert c.read("f", 99) == b""
    c.write("f", b"E", 1)
    assert c.read("f") == b"hEllo"
    c.write("f", b"new")
    assert c.read("f") == b"new", "the end of the old content stays"
    stat = c.stat("f")
    assert (stat.size, stat.kind, stat.links) == (3, "file", 1), stat
    assert abs(stat.modified - time.time()) < 600
    with fails(FileNotFoundError, errno.ENOENT, "none"):
        c.read("none")
    c.mkdir("d")
    with fails(FileExistsError):
        c.mkdir("d")
    c.rename("f", "d/g")
    with fails(OSError, errno.ENOTEMPTY):
        c.rmdir("d")
    assert c.listdir() == ["d"] and c.listdir("d") == ["g"]
    assert c.stat("d").kind == "directory"
    with fails(NotADirectoryError):
        c.listdir("d/g")
    c.unlink("d/g")
    c.rmdir("d")
    assert c.listdir("/") == []
    with fails(TypeError):
        c.write("f", "text")
    with fails(OverflowError):
        c.read("f", -1)


def an_open_file(c):
    with fails(FileNotFoundError):
        c.open("o")
    with fails(ValueError, words="TextIOWrapper"):
        c.open("o", "w")
    with c.open("o", "w+b") as f:
        assert isinstance(f, kiseki.File) and isinstance(f, io.RawIOBase)
        assert f.write(b"0123456789") == 10 and f.tell() == 10
        assert f.write(memoryview(b"ab")) == 2
        assert f.seek(-3, os.SEEK_END) == 9 and f.read() == b"9ab"
        assert f.seek(2) == 2 and f.read(3) == b"234" and f.tell() == 5
        into = bytearray(4)
        assert f.readinto(into) == 4 and into == b"5678"
        assert f.pread(2, 0) == b"01" and f.tell() == 9
        with client() as other:
            assert other.read("o") == b"", "the next line shows nothing"
            f.flush()
            assert other.read("o") == b"0123456789ab"
        assert f.truncate(3) == 3 and f.stat().size == 3
        assert f.readable() and f.writable() and f.seekable()
        with fails(OSError, errno.EBUSY, "files are open"):
            c.close()
    assert f.closed and c.read("o") == b"012"
    f.close()
    with fails(ValueError, words="closed"):
        f.read(1)
    with c.open("o", "ab") as f:
        f.write(b"!")
        assert f.tell() == 4
        assert f.write(b"") == 0 and f.tell() == 4
        with fails(io.UnsupportedOperation):
            f.read(1)
    with c.open("o") as f:
        assert f.read(2) == b"01" and list(f) == [b"2!"]
        with fails(io.UnsupportedOperation):
            f.write(b"x")
    with fails(FileExistsError):
        c.open("o", "xb")
    # With what Python has for files.
    with c.open("o", "wb") as f:
        pickle.dump({"a": list(range(1000))}, f)
    with io.BufferedReader(c.open("o", "rb")) as f:
        assert pickle.load(f) == {"a": list(range(1000))}
    with io.TextIOWrapper(io.BufferedWriter(c.open("o", "wb"))) as f:
        json.dump(["text"], f)
    with io.TextIOWrapper(c.open("o", "rb")) as f:
        assert json.load(f) == ["text"]
    # flush() of Python's own writer stores nothing, and that of buffered() does.
    with client() as other:
        for text in (False, True):
            f = c.open("o", "wb")
            writer = io.BufferedWriter(f)
            writer.write(b"1")
            writer.flush()
            assert other.read("o") == b""
            f.flush()
            assert other.read("o") == b"1"
            writer.close()
            writer = c.open("o", "wb").buffered()
            if text:
                writer = io.TextIOWrapper(writer)
            writer.write("22" if text else b"22")
            assert other.read("o") == b""
            writer.flush()
            assert other.read("o") == b"22"
            writer.close()
    c.unlink("o")


def threads(c):
    wrong = []

    def one(n):
        try:
            for _ in range(10):
                c.write(f"t{n}", bytes([n]) * 5000)
                assert c.read(f"t{n}") == bytes([n]) * 5000
            c.unlink(f"t{n}")
        except BaseException as e:
            wrong.append(e)

    both = [threading.Thread(target=one, args=(n,)) for n in range(8)]
    for thread in both:
        thread.start()
    for thread in both:
        thread.join()
    assert not wrong, wrong


def a_fork(c):
    child = os.fork()
    if child == 0:
        done = 1
        try:
            with fails(OSError, errno.EINVAL, "fork"):
                c.stat("/")
            with client() as own:
                own.stat("/")
            done = 0
        finally:
            os._exit(done)
    assert os.waitpid(child, 0)[1] == 0


def a_fork_while_a_thread_reads(c):
    """A lock that a thread had is never given back in the child, which must not wait for it."""
    f = c.open("locked", "w+b")
    has, done = threading.Event(), threading.Event()

    def hold():
        with f._moves:
            has.set()
            done.wait()

    holds = threading.Thread(target=hold)
    holds.start()
    has.wait()
    child = os.fork()
    if child == 0:
        signal.alarm(10)
        wrong = 1
        try:
            for does in (
                lambda: f.read(1),
                f.read,
                lambda: f.readinto(bytearray(1)),
                lambda: f.write(b"x"),
                lambda: f.seek(0),
                f.tell,
                f.flush,
                f.stat,
                f.close,
                c.cache_stats,
                c.close,
            ):
                with fails(OSError, errno.EINVAL, "fork"):
                    does()
            assert f.closed
            wrong = 0
        finally:
            os._exit(wrong)
    ended = os.waitpid(child, 0)[1]
    done.set()
    holds.join()
    f.close()
    c.unlink("locked")
    assert ended == 0, f"the child ended with {ended}"


def others(alice):
    with fails(OSError, errno.ENOTCONN, "cannot connect"):
        client(cert="wrong-")
    with fails(PermissionError, words="token"):
        client("nobody")
    with fails(OSError, errno.EINVAL, "HOST:PORT"):
        kiseki.Client("node")
    with fails(OSError, errno.EINVAL, "unknown"):
        client(cache_dir=DIR, cache_mode="orgnic")
    alice.write("hers", b"private")
    with client("bob") as bob:
        assert "hers" in bob.listdir()
        for does in (
            lambda: bob.read("hers"),
            lambda: bob.write("hers", b"x"),
            lambda: bob.open("hers", "rb+"),
        ):
            with fails(PermissionError, words="hers"):
                does()
    with client(None, "other-") as other:
        with fails(OSError):
            other.read("hers")
    assert alice.read("hers") == b"private"
    alice.unlink("hers")


def a_token_that_ends():
    """The reason is in the error: a library has no log."""
    with open(f"{DIR}/alice") as f:
        token = f.read()
    with open(f"{DIR}/ends", "w") as f:
        f.write(token)
    with client("ends") as c:
        c.listdir()
        with open(f"{DIR}/ends", "w") as f:
            f.write(token.rsplit(".", 1)[0] + ".b3RoZXI")
        # The file is read every 10 seconds.
        began = time.monotonic()
        while True:
            try:
                c.listdir()
            except PermissionError as e:
                assert "the cluster does not take the token: " in str(e), e
                break
            assert time.monotonic() - began < 60
            time.sleep(0.2)


def staged(alice):
    with fails(OSError, errno.EINVAL, "cache directory"):
        alice.stage("set")
    os.mkdir(f"{DIR}/cache")
    if os.geteuid() != 0:
        limits = resource.getrlimit(resource.RLIMIT_MEMLOCK)
        resource.setrlimit(resource.RLIMIT_MEMLOCK, (0, limits[1]))
        with fails(PermissionError, words="ulimit -l"):
            client(cache_dir=f"{DIR}/cache")
        resource.setrlimit(resource.RLIMIT_MEMLOCK, limits)
    with client(cache_dir=f"{DIR}/cache", cache_mode="pinned") as c:
        c.mkdir("set")
        c.write("set/a", b"stage")
        with fails(ValueError):
            c.stage("set", -1)
        c.stage("set", timeout=60)
        assert c.read("set/a") == b"stage"
        stats = c.cache_stats()
        assert stats.l2_hits == 1 and stats.l2_bytes >= 5, stats
        c.release("set")
        with fails(FileNotFoundError, words="nothing was staged"):
            c.release("set")
    assert os.listdir(f"{DIR}/cache") == []


def cut(c):
    """The node goes away after a write was taken, and before it is stored."""
    f = c.open("late", "wb")
    f.write(b"never stored")
    log = c.open("log", "ab")
    log.write(b"one")
    print("cut", flush=True)
    assert sys.stdin.readline() == "gone\n"
    # It is taken, and where it ends is known without the node.
    began = time.monotonic()
    assert log.write(b"two") == 3 and log.tell() == 6
    # Ctrl-C while it waits. Nothing is lost by that.
    threading.Timer(0.5, signal.raise_signal, [signal.SIGINT]).start()
    with fails(KeyboardInterrupt):
        f.flush()
    # A handler that only returns. It may use the file.
    heard = []
    signal.signal(signal.SIGINT, lambda *_: heard.append(f.write(b"!")))
    threading.Timer(0.5, signal.raise_signal, [signal.SIGINT]).start()
    with fails(InterruptedError):
        f.flush()
    signal.signal(signal.SIGINT, signal.default_int_handler)
    assert heard == [1] and f.tell() == 13, heard
    assert time.monotonic() - began < 5
    told = []

    def store():
        try:
            f.flush()
        except OSError as e:
            told.append(e)

    def end():
        with fails(OSError, errno.EIO, "may be stored"):
            log.close()
        told.append(log)

    ending = threading.Thread(target=end)
    ending.start()
    storing = threading.Thread(target=store)
    storing.start()
    # Python goes on while the other thread waits.
    began, ticks = time.monotonic(), 0
    while ticks < 20:
        time.sleep(0.01)
        ticks += 1
    assert time.monotonic() - began < 5 and storing.is_alive()
    storing.join()
    ending.join()
    assert log in told
    told.remove(log)
    assert told and told[0].errno == errno.EIO, told
    assert "may be stored, in whole or in part" in str(told[0]), told
    assert "connecting anew failed: " in str(told[0]), told
    with fails(OSError, errno.EIO, "may be stored"):
        f.close()
    assert f.closed


with client() as c:
    files(c)
    an_open_file(c)
    threads(c)
    a_fork(c)
    a_fork_while_a_thread_reads(c)
    others(c)
    a_token_that_ends()
    staged(c)
    cut(c)
with fails(OSError, errno.EBADF, "closed"):
    c.stat("/")
print("done")
