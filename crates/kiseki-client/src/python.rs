//! The Python library: [`crate::files`] with a Python face.
//!
//! It is the module `kiseki`. `cargo build -p kiseki-client --features python --lib` makes
//! `libkiseki_client.so`, which Python finds as `kiseki.so`. See `docs/clients/python-and-c.md`.
//!
//! Python runs on while a call waits. Nothing that Python could change meanwhile is looked at
//! then: what is written is `bytes`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use parking_lot::Mutex;
use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use crate::files::{Failure, Files, How, OpenFile, Options};
use crate::fuse_fs::{FileAttr, FileKind};
use crate::interrupt::unless;

/// `OSError`, or what Python makes of it for this errno, such as `FileNotFoundError`.
impl From<Failure> for PyErr {
    fn from(Failure { errno, why }: Failure) -> Self {
        PyOSError::new_err((errno, why))
    }
}

/// Whether Ctrl-C was pressed, and then it counts as not pressed. Only on the main thread. Python
/// does nothing about it yet: what its handler does could need a file that is locked now.
#[allow(unsafe_code)]
fn is_interrupted() -> bool {
    // SAFETY: this thread is attached, which is all that it needs.
    let asked = Python::try_attach(|_| unsafe { pyo3::ffi::PyOS_InterruptOccurred() });
    asked.is_some_and(|asked| asked != 0)
}

/// Does `what` while other threads of Python run. Ctrl-C ends it if it waits.
#[allow(unsafe_code)]
fn waits<T: Send>(py: Python<'_>, what: impl FnOnce() -> Result<T, Failure> + Send) -> PyResult<T> {
    let (done, is_over) = py.detach(move || unless(is_interrupted, what));
    if is_over {
        // Now Python may do what it does, which is to raise an exception or what the program said.
        // SAFETY: as above.
        unsafe { pyo3::ffi::PyErr_SetInterrupt() };
        py.check_signals()?;
    }
    Ok(done?)
}

/// Has `last` go while other threads of Python run: it may wait for one of them.
fn goes<T: Send>(last: T) {
    let mut last = Some(last);
    Python::try_attach(|py| py.detach(|| drop(last.take())));
}

/// A bucket, as the holder of one certificate and token has it.
///
/// What is not given is taken from the environment variable that `kiseki-client mount` reads, if
/// there is one. Several threads may use one Client. A Client does not work in a process that was
/// forked after it was made.
#[pyclass(frozen, module = "kiseki")]
struct Client(Mutex<Option<Arc<Files>>>);

impl Client {
    /// Does `what` while other threads of Python run.
    fn call<T: Send>(
        &self,
        py: Python<'_>,
        what: impl FnOnce(&Arc<Files>) -> Result<T, Failure> + Send,
    ) -> PyResult<T> {
        let files = self.0.lock().clone();
        let closed = || Failure::new(libc::EBADF, "the client is closed");
        let files = files.ok_or_else(closed)?;
        // If it was closed meanwhile, this is the last that has it, and waits for its end.
        waits(py, move || what(&files))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        goes(self.0.get_mut().take());
    }
}

fn whole(file: &OpenFile, at: u64, size: usize) -> Result<Vec<u8>, Failure> {
    let mut all = Vec::new();
    file.read(at, size, |_, part| all.extend_from_slice(part))?;
    Ok(all)
}

/// The modes of Python's `open`.
fn how(mode: &str) -> PyResult<How> {
    let wrong = || {
        let why = format!(
            "the mode {mode:?} is none of rb, wb, xb, ab, with or without +; for text put an \
             io.TextIOWrapper around the file"
        );
        PyValueError::new_err(why)
    };
    let (kind, plus) = match mode {
        "rb" | "wb" | "xb" | "ab" => (mode, false),
        "rb+" | "r+b" | "wb+" | "w+b" | "xb+" | "x+b" | "ab+" | "a+b" => (mode, true),
        _ => return Err(wrong()),
    };
    let is = |letter| kind.starts_with(letter);
    Ok(How {
        read: is('r') || plus,
        write: !is('r') || plus,
        create: !is('r'),
        exclusive: is('x'),
        truncate: is('w'),
        append: is('a'),
    })
}

#[pymethods]
impl Client {
    #[new]
    #[pyo3(signature = (address, *, ca_file=None, cert_file=None, key_file=None, token_file=None,
        bucket=None, connections=None, cache_dir=None, cache_mode=None, cache_max_bytes=None,
        cache_pool_id=None))]
    #[allow(clippy::too_many_arguments)] // They have names in Python.
    fn new(
        py: Python<'_>,
        address: String,
        ca_file: Option<PathBuf>,
        cert_file: Option<PathBuf>,
        key_file: Option<PathBuf>,
        token_file: Option<PathBuf>,
        bucket: Option<String>,
        connections: Option<usize>,
        cache_dir: Option<PathBuf>,
        cache_mode: Option<String>,
        cache_max_bytes: Option<u64>,
        cache_pool_id: Option<String>,
    ) -> PyResult<Self> {
        let options = Options {
            address,
            ca_file,
            cert_file,
            key_file,
            token_file,
            bucket,
            connections,
            cache_dir,
            cache_mode,
            cache_max_bytes,
            cache_pool_id,
        };
        let files = waits(py, || Files::open(&options))?;
        Ok(Self(Mutex::new(Some(files))))
    }

    /// The bytes of a file from offset on: size of them, or all there are.
    #[pyo3(signature = (path, offset=0, size=None))]
    fn read<'py>(
        &self,
        py: Python<'py>,
        path: &str,
        offset: u64,
        size: Option<usize>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let read = How {
            read: true,
            ..How::default()
        };
        let most = usize::try_from(isize::MAX).unwrap_or(0);
        let all = self.call(py, |files| {
            let file = files.open_file(path, read)?;
            let left = most.saturating_sub(usize::try_from(offset).unwrap_or(most));
            whole(&file, offset, size.unwrap_or(left).min(left))
        })?;
        Ok(PyBytes::new(py, &all))
    }

    /// Makes data the content of a file, and stores it. With an offset, writes it there and leaves
    /// the rest of the file as it is. The file is made if it is not there.
    ///
    /// Without an offset it does as open(path, "wb") does: first it cuts the file, and then it
    /// writes. Meanwhile others may see it empty, and if it raises the old content is gone. To
    /// replace a file safely, write another name and `rename()` it.
    #[pyo3(signature = (path, data, offset=None))]
    fn write(&self, py: Python<'_>, path: &str, data: &[u8], offset: Option<u64>) -> PyResult<()> {
        self.call(py, |files| files.store(path, offset, data))
    }

    /// Opens a file: see File. The mode is as for Python's own `open`, and binary.
    #[pyo3(signature = (path, mode="rb"))]
    fn open<'py>(&self, py: Python<'py>, path: &str, mode: &str) -> PyResult<Bound<'py, PyAny>> {
        let how = how(mode)?;
        let file = self.call(py, |files| files.open_file(path, how))?;
        let class = py.import("kiseki")?.getattr("File")?;
        // As Python writes it: rb+.
        let plus = if mode.contains('+') { "+" } else { "" };
        let mode = format!("{}b{plus}", &mode[..1]);
        class.call1((Handle(Some(file)), path, mode))
    }

    fn stat(&self, py: Python<'_>, path: &str) -> PyResult<Stat> {
        Ok(Stat::from(&self.call(py, |files| files.stat(path))?))
    }

    /// The names in a directory.
    #[pyo3(signature = (path="/"))]
    fn listdir(&self, py: Python<'_>, path: &str) -> PyResult<Vec<String>> {
        let all = self.call(py, |files| files.list(path))?;
        Ok(all.iter().map(|entry| entry.name.clone()).collect())
    }

    fn mkdir(&self, py: Python<'_>, path: &str) -> PyResult<()> {
        self.call(py, |files| files.mkdir(path))
    }

    fn rmdir(&self, py: Python<'_>, path: &str) -> PyResult<()> {
        self.call(py, |files| files.rmdir(path))
    }

    fn unlink(&self, py: Python<'_>, path: &str) -> PyResult<()> {
        self.call(py, |files| files.unlink(path))
    }

    /// Gives a file another name, in the place of the file that had it.
    fn rename(&self, py: Python<'_>, old: &str, new: &str) -> PyResult<()> {
        self.call(py, |files| files.rename(old, new))
    }

    /// Fetches a file, or all that is below a directory, into the cache directory, where it stays
    /// until it is released or the client is closed. After timeout seconds it is given up.
    #[pyo3(signature = (path, timeout=None))]
    fn stage(&self, py: Python<'_>, path: &str, timeout: Option<f64>) -> PyResult<()> {
        let seconds = |s| Duration::try_from_secs_f64(s);
        let within = timeout.map(seconds).transpose();
        let within = within.map_err(|e| PyValueError::new_err(format!("timeout: {e}")))?;
        self.call(py, |files| files.stage(path, within))
    }

    /// Gives up what was staged with this path.
    fn release(&self, py: Python<'_>, path: &str) -> PyResult<()> {
        self.call(py, |files| files.release(path))
    }

    fn cache_stats(&self, py: Python<'_>) -> PyResult<CacheStats> {
        let counted = self.call(py, |files| files.counted())?;
        Ok(CacheStats {
            l2_hits: counted.from_disk,
            misses: counted.from_server,
            bypasses: counted.aside,
            l2_bytes: counted.bytes,
            wipes: counted.wipes,
        })
    }

    /// Ends the connection. An `OSError` with EBUSY: files are open, and the client still works.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        if self.0.lock().is_none() {
            return Ok(());
        }
        self.call(py, |files| files.close())?;
        let last = self.0.lock().take();
        py.detach(|| drop(last));
        Ok(())
    }

    fn __enter__(this: Py<Self>) -> Py<Self> {
        this
    }

    #[pyo3(signature = (*_why))]
    fn __exit__(&self, py: Python<'_>, _why: &Bound<'_, pyo3::types::PyTuple>) -> PyResult<()> {
        self.close(py)
    }
}

/// What File has of the library.
#[pyclass(frozen, module = "kiseki")]
struct Handle(Option<OpenFile>);

impl Handle {
    fn file(&self) -> PyResult<&OpenFile> {
        let none = || Failure::new(libc::EBADF, "it is closed");
        Ok(self.0.as_ref().ok_or_else(none)?)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        goes(self.0.take());
    }
}

#[pymethods]
impl Handle {
    /// Fails in a fork of the process that opened the file.
    fn check_process(&self) -> PyResult<()> {
        Ok(self.file()?.check_process()?)
    }

    fn read<'py>(
        &self,
        py: Python<'py>,
        offset: u64,
        size: usize,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let file = self.file()?;
        let read = waits(py, || whole(file, offset, size))?;
        Ok(PyBytes::new(py, &read))
    }

    /// Returns where it ends in the file, which is elsewhere if the file was opened to append.
    fn write(&self, py: Python<'_>, offset: u64, data: &[u8]) -> PyResult<u64> {
        let file = self.file()?;
        waits(py, || file.write(offset, data))
    }

    fn truncate(&self, py: Python<'_>, size: u64) -> PyResult<()> {
        let file = self.file()?;
        waits(py, || file.set_size(size))
    }

    fn stat(&self, py: Python<'_>) -> PyResult<Stat> {
        let file = self.file()?;
        Ok(Stat::from(&waits(py, || file.stat())?))
    }

    fn fsync(&self, py: Python<'_>) -> PyResult<()> {
        let file = self.file()?;
        waits(py, || file.fsync())
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let file = self.file()?;
        waits(py, || file.close())
    }
}

/// What is known of a file. kind is "file", "directory" or "symlink", and modified is when its
/// content was last stored, in seconds since 1970.
#[pyclass(frozen, get_all, module = "kiseki")]
struct Stat {
    size: u64,
    kind: &'static str,
    mode: u32,
    links: u32,
    modified: f64,
    /// The same for as long as the file lives, under every name.
    id: u64,
    /// Another number for each content that was stored.
    version: u64,
}

impl From<&FileAttr> for Stat {
    fn from(attr: &FileAttr) -> Self {
        let modified = attr.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        Self {
            size: attr.size,
            kind: match attr.kind {
                FileKind::Regular => "file",
                FileKind::Directory => "directory",
                FileKind::Symlink => "symlink",
            },
            mode: attr.mode,
            links: attr.nlink,
            modified: modified.as_secs_f64(),
            id: attr.id,
            version: attr.version,
        }
    }
}

#[pymethods]
impl Stat {
    fn __repr__(&self) -> String {
        let Self {
            size, kind, mode, ..
        } = self;
        format!("Stat(size={size}, kind={kind:?}, mode=0o{mode:o})")
    }
}

/// What the cache did since the client was made. Without a cache directory all of it is 0.
#[pyclass(frozen, get_all, module = "kiseki")]
struct CacheStats {
    /// Parts of reads that came from the cache directory.
    l2_hits: u64,
    /// Parts of reads that came from the cluster.
    misses: u64,
    /// Reads that could not use the cache.
    bypasses: u64,
    /// How much is in the directory now.
    l2_bytes: u64,
    /// How often all of it was dropped.
    wipes: u64,
}

#[pymethods]
impl CacheStats {
    fn __repr__(&self) -> String {
        let Self {
            l2_hits,
            misses,
            bypasses,
            l2_bytes,
            wipes,
        } = self;
        format!(
            "CacheStats(l2_hits={l2_hits}, misses={misses}, bypasses={bypasses}, \
             l2_bytes={l2_bytes}, wipes={wipes})"
        )
    }
}

/// The files of a Kiseki bucket, without a mount.
#[pymodule]
fn kiseki(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let code = pyo3::ffi::c_str!(include_str!("python/file.py"));
    let file = PyModule::from_code(m.py(), code, c"kiseki/file.py", c"kiseki._file")?;
    m.add("File", file.getattr("File")?)?;
    m.add_class::<Client>()?;
    m.add_class::<Stat>()?;
    m.add_class::<CacheStats>()?;
    Ok(())
}
