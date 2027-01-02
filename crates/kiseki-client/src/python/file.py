import io
import os
import threading


class File(io.RawIOBase):
    """A file of a bucket that is open, as Client.open() gives it.

    What was written is stored when flush() or close() returns without an exception, and not
    before. If one of them raises, it may be stored, in whole or in part, or not at all: open the
    file again, and look before you write it again. Use `with`: a file that is only forgotten has
    nobody to tell if that fails.

    One program at a time may append to a file. Two that do so at once overwrite each other, and
    no call fails. Let each write a file of its own, or one of them write for all.

    There is no buffer in Python, and no text mode. To read, wrap it in io.BufferedReader or
    io.TextIOWrapper. To write many small pieces, use buffered(), and
    io.TextIOWrapper(f.buffered()) for text. With an io.BufferedWriter of your own, flush() stores
    nothing: Python does not pass it on. Call f.flush() after it, or close it.

    Several threads may use one file. For reads and writes that do not share the position, use
    pread() and pwrite().
    """

    def __init__(self, file, name, mode):
        self._file = file
        self._at = 0
        self._moves = threading.RLock()
        self.name = name
        self.mode = mode

    def __repr__(self):
        state = "closed " if self.closed else ""
        return f"<{state}kiseki.File name={self.name!r} mode={self.mode!r}>"

    def _open(self):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if self._file is not None:
            # Before any lock: in a fork a thread that is not there may have it.
            self._file.check_process()
        return self._file

    def _may(self, what, may):
        self._open()
        if not may:
            raise io.UnsupportedOperation(f"{self.name}: not open for {what}")

    def readable(self):
        self._open()
        return "r" in self.mode or "+" in self.mode

    def writable(self):
        self._open()
        return self.mode != "rb"

    def seekable(self):
        self._open()
        return True

    def pread(self, size, offset):
        """Up to size bytes from offset on: fewer where the file ends."""
        self._may("reading", self.readable())
        return self._file.read(offset, size)

    def pwrite(self, data, offset):
        """Writes all of data at offset, and returns how much that was."""
        return self._put(data, offset)[0]

    def _put(self, data, offset):
        self._may("writing", self.writable())
        data = data if type(data) is bytes else bytes(memoryview(data))
        return len(data), self._file.write(offset, data)

    def read(self, size=-1):
        if size is None or size < 0:
            return self.readall()
        self._open()
        with self._moves:
            data = self.pread(size, self._at)
            self._at += len(data)
        return data

    def readall(self):
        parts = []
        while True:
            part = self.read(8 << 20)
            if not part:
                return b"".join(parts)
            parts.append(part)

    def readinto(self, buffer):
        view = memoryview(buffer).cast("B")
        data = self.read(len(view))
        view[: len(data)] = data
        return len(data)

    def write(self, data):
        self._open()
        with self._moves:
            wrote, self._at = self._put(data, self._at)
        return wrote

    def seek(self, offset, whence=os.SEEK_SET):
        self._open()
        with self._moves:
            if whence == os.SEEK_CUR:
                offset += self._at
            elif whence == os.SEEK_END:
                offset += self.stat().size
            elif whence != os.SEEK_SET:
                raise ValueError(f"invalid whence ({whence}, should be 0, 1 or 2)")
            if offset < 0:
                raise ValueError(f"negative seek position {offset}")
            self._at = offset
        return offset

    def tell(self):
        self._open()
        return self._at

    def truncate(self, size=None):
        self._may("writing", self.writable())
        size = self._at if size is None else size
        self._file.truncate(size)
        return size

    def stat(self):
        return self._open().stat()

    def buffered(self, buffer_size=io.DEFAULT_BUFFER_SIZE):
        """An io.BufferedWriter of this file whose flush() stores what was written."""
        return _Buffered(self, buffer_size)

    def flush(self):
        """Stores what was written. If it raises, that may be stored, in whole or in part, or not
        at all, and the file has to be opened again. After a KeyboardInterrupt or an
        InterruptedError it is still here, and flush() may be called again."""
        if self._open() is not None and self.writable():
            self._file.fsync()

    def close(self):
        """Stores what was written, and closes the file also if that fails. What was written may
        then be stored, in whole or in part, or not at all."""
        if self.closed:
            return
        file, self._file = self._file, None
        try:
            # It wants to flush, and there is nothing left to do it with.
            super().close()
        finally:
            if file is not None:
                file.close()


class _Buffered(io.BufferedWriter):
    def flush(self):
        super().flush()
        self.raw.flush()


# That is where a program finds it.
File.__module__ = "kiseki"
