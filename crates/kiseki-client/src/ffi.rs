//! The C library: [`crate::files`] with a C face, whose manual is `include/kiseki_client.h`.
//!
//! Every pointer that C gives is asked by the verified checks in [`crate::ffi_kernel`] before it
//! is used. Nothing here panics on purpose, and what can be foreseen is a status: the release
//! build ends the whole program on a panic.

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub use crate::ffi_kernel::{
    kiseki_ffi_check_nonnull, kiseki_ffi_check_slice_ptr, kiseki_ffi_write_u64_out,
    KisekiCacheStats, KisekiStatus,
};
use crate::files::{Failure, Files, How, OpenFile, Options};
use crate::fuse_fs::{FileAttr, FileKind};

/// A bucket that is open.
pub struct KisekiHandle(Arc<Files>);

/// A file that is open.
pub struct KisekiFile(OpenFile);

/// What was in a directory.
pub struct KisekiList {
    entries: Vec<(CString, u32)>,
    next: usize,
}

/// `KisekiOptions` of the header. Fields are added at the end only.
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(missing_docs)] // The header says what they are.
pub struct KisekiOptions {
    pub struct_size: u64,
    pub address: *const c_char,
    pub ca_file: *const c_char,
    pub cert_file: *const c_char,
    pub key_file: *const c_char,
    pub token_file: *const c_char,
    pub bucket: *const c_char,
    pub connections: u64,
    pub cache_dir: *const c_char,
    pub cache_mode: *const c_char,
    pub cache_max_bytes: u64,
    pub cache_pool_id: *const c_char,
}

/// `KisekiStat` of the header. Fields are added at the end only.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(missing_docs)] // The header says what they are.
pub struct KisekiStat {
    pub struct_size: u64,
    pub size: u64,
    pub id: u64,
    pub version: u64,
    pub modified_sec: i64,
    pub modified_nsec: u32,
    pub kind: u32,
    pub mode: u32,
    pub links: u32,
}

/// `KISEKI_KIND_*`
fn number_of(kind: FileKind) -> u32 {
    match kind {
        FileKind::Regular => 1,
        FileKind::Directory => 2,
        FileKind::Symlink => 3,
    }
}

impl From<&FileAttr> for KisekiStat {
    fn from(attr: &FileAttr) -> Self {
        let modified = attr.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        Self {
            struct_size: size_of::<Self>() as u64,
            size: attr.size,
            id: attr.id,
            version: attr.version,
            modified_sec: i64::try_from(modified.as_secs()).unwrap_or(i64::MAX),
            modified_nsec: modified.subsec_nanos(),
            kind: number_of(attr.kind),
            mode: attr.mode,
            links: attr.nlink,
        }
    }
}

// ---------------------------------------------------------------------------
// What went wrong
// ---------------------------------------------------------------------------

thread_local! {
    /// Of the last call on this thread that failed.
    static LAST: RefCell<(i32, CString)> = RefCell::default();
}

fn status_of(errno: i32) -> KisekiStatus {
    match errno {
        libc::ENOENT => KisekiStatus::NotFound,
        libc::EACCES | libc::EPERM | libc::EROFS => KisekiStatus::PermissionDenied,
        libc::EINVAL | libc::EBADF | libc::EILSEQ | libc::ENAMETOOLONG => {
            KisekiStatus::InvalidArgument
        }
        libc::ETIMEDOUT => KisekiStatus::TimedOut,
        libc::ENOTCONN
        | libc::ECONNREFUSED
        | libc::ECONNRESET
        | libc::ECONNABORTED
        | libc::EPIPE
        | libc::EHOSTUNREACH
        | libc::ENETUNREACH => KisekiStatus::NotConnected,
        _ => KisekiStatus::IoError,
    }
}

/// The status, after the rest was put where the caller finds it.
fn told(result: Result<(), Failure>) -> KisekiStatus {
    let Err(Failure { errno, why }) = result else {
        return KisekiStatus::Ok;
    };
    let why: Vec<u8> = why.bytes().filter(|byte| *byte != 0).collect();
    let why = CString::new(why).unwrap_or_default();
    // It fails only on a thread that is ending, which asks nothing any more.
    let _ = LAST.try_with(|last| last.replace((errno, why)));
    status_of(errno)
}

fn wrong(why: impl Into<String>) -> Failure {
    Failure::new(libc::EINVAL, why)
}

/// Why the last call on this thread that failed did, in words. Never null.
#[no_mangle]
pub extern "C" fn kiseki_last_error() -> *const c_char {
    let last = LAST.try_with(|last| last.borrow().1.as_ptr());
    last.unwrap_or(c"".as_ptr())
}

/// The same as an errno, or 0.
#[no_mangle]
pub extern "C" fn kiseki_last_errno() -> i32 {
    LAST.try_with(|last| last.borrow().0).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// What C gives
// ---------------------------------------------------------------------------

/// Whether `ptr` may be looked at.
fn there<T>(ptr: *const T, what: &str) -> Result<(), Failure> {
    // SAFETY: it asks only whether it is null.
    match unsafe { kiseki_ffi_check_nonnull(ptr.cast()) } {
        KisekiStatus::Ok => Ok(()),
        _ => Err(wrong(format!("{what} is NULL"))),
    }
}

/// # Safety
/// `ptr` is null or of a live value, and stays so while this is used.
unsafe fn of<'a, T>(ptr: *const T, what: &str) -> Result<&'a T, Failure> {
    there(ptr, what)?;
    // SAFETY: it is not null, and the caller says the rest.
    Ok(unsafe { &*ptr })
}

/// # Safety
/// `ptr` is null or of a string that ends with a zero byte, and stays so while this is used.
unsafe fn text<'a>(ptr: *const c_char, what: &str) -> Result<&'a str, Failure> {
    there(ptr, what)?;
    // SAFETY: as above.
    let text = unsafe { CStr::from_ptr(ptr) }.to_str();
    text.map_err(|_| Failure::new(libc::EILSEQ, format!("{what} is not UTF-8")))
}

/// # Safety
/// As [`text`].
unsafe fn maybe_text(ptr: *const c_char, what: &str) -> Result<Option<String>, Failure> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: as the caller says.
    unsafe { text(ptr, what) }.map(|text| Some(text.to_owned()))
}

/// A path of this machine, which need not be UTF-8.
///
/// # Safety
/// As [`text`].
unsafe fn maybe_file(ptr: *const c_char) -> Option<PathBuf> {
    // SAFETY: as the caller says.
    let path = (!ptr.is_null()).then(|| unsafe { CStr::from_ptr(ptr) })?;
    Some(OsStr::from_bytes(path.to_bytes()).into())
}

/// A buffer: no slice of Rust is longer than `isize::MAX`.
fn length(ptr: *const u8, len: u64, what: &str) -> Result<usize, Failure> {
    // SAFETY: it asks only whether it is null.
    if unsafe { kiseki_ffi_check_slice_ptr(ptr, len) } != KisekiStatus::Ok {
        return Err(wrong(format!("{what} is NULL")));
    }
    let long = || wrong(format!("{what} cannot be {len} bytes long"));
    isize::try_from(len).map_err(|_| long())?;
    usize::try_from(len).map_err(|_| long())
}

/// # Safety
/// `data` is null or has `len` bytes, which nobody changes while this is used.
unsafe fn bytes<'a>(data: *const u8, len: u64) -> Result<&'a [u8], Failure> {
    let len = length(data, len, "data")?;
    if len == 0 {
        return Ok(&[]);
    }
    // SAFETY: it is not null and not too long, and the caller says the rest.
    Ok(unsafe { std::slice::from_raw_parts(data, len) })
}

/// A struct that grows at its end is no longer than this in any version. What is not set by the
/// caller is likely to be more.
const LONGEST: u64 = 4096;

/// How much of a struct a caller has, which says so in front.
///
/// # Safety
/// `ptr` is null or has a `u64` in front.
unsafe fn size_of_theirs<T>(ptr: *const T, least: usize, init: &str) -> Result<usize, Failure> {
    there(ptr, "the struct")?;
    // SAFETY: it is not null, and the caller says the rest.
    let size = unsafe { ptr.cast::<u64>().read_unaligned() };
    let fits = (least as u64..=LONGEST).contains(&size) && size % 8 == 0;
    let size = usize::try_from(size).ok().filter(|_| fits);
    size.ok_or_else(|| wrong(format!("struct_size is wrong: start with {init}")))
}

/// # Safety
/// `ptr` is null, or has as many bytes as its `struct_size` says, and its strings end with a zero.
unsafe fn options(ptr: *const KisekiOptions) -> Result<Options, Failure> {
    let least = std::mem::offset_of!(KisekiOptions, ca_file);
    // SAFETY: as the caller says.
    let size = unsafe { size_of_theirs(ptr, least, "KISEKI_OPTIONS_INIT") }?;
    let ours = size_of::<KisekiOptions>();
    // A program that is newer than this library, and wants something that it does not know.
    // SAFETY: the caller has `size` bytes.
    let more = (ours..size).any(|at| unsafe { ptr.cast::<u8>().add(at).read() } != 0);
    if more {
        return Err(wrong(
            "an option is set that this version of the library does not know",
        ));
    }
    let mut theirs = std::mem::MaybeUninit::<KisekiOptions>::zeroed();
    // SAFETY: both have that many bytes. Zeros are a valid value of every field, and so is what
    // the caller has there.
    let o = unsafe {
        let to = theirs.as_mut_ptr().cast::<u8>();
        std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), to, size.min(ours));
        theirs.assume_init()
    };
    let too_many = |_| wrong("too many connections");
    // SAFETY: the strings are as the caller says.
    unsafe {
        Ok(Options {
            address: text(o.address, "the address")?.to_owned(),
            ca_file: maybe_file(o.ca_file),
            cert_file: maybe_file(o.cert_file),
            key_file: maybe_file(o.key_file),
            token_file: maybe_file(o.token_file),
            bucket: maybe_text(o.bucket, "the bucket")?,
            connections: match o.connections {
                0 => None,
                more => Some(usize::try_from(more).map_err(too_many)?),
            },
            cache_dir: maybe_file(o.cache_dir),
            cache_mode: maybe_text(o.cache_mode, "the cache mode")?,
            cache_max_bytes: (o.cache_max_bytes != 0).then_some(o.cache_max_bytes),
            cache_pool_id: maybe_text(o.cache_pool_id, "the cache pool")?,
        })
    }
}

/// Fills as much of a `KisekiStat` as the caller has.
///
/// # Safety
/// `out` is null, or has as many bytes as its `struct_size` says.
unsafe fn put_stat(
    out: *mut KisekiStat,
    get: impl FnOnce() -> Result<FileAttr, Failure>,
) -> Result<(), Failure> {
    let least = size_of::<KisekiStat>();
    // SAFETY: as the caller says.
    let size = unsafe { size_of_theirs(out, least, "KISEKI_STAT_INIT") }?;
    let stat = KisekiStat {
        struct_size: size as u64,
        ..KisekiStat::from(&get()?)
    };
    // SAFETY: there is room for this one. What a newer program has behind it stays as it was.
    unsafe { out.write_unaligned(stat) };
    Ok(())
}

const READ: u32 = 1;
const WRITE: u32 = 2;
const CREATE: u32 = 4;
const EXCLUSIVE: u32 = 8;
const TRUNCATE: u32 = 16;
const APPEND: u32 = 32;

fn how(flags: u32) -> Result<How, Failure> {
    if flags & !(READ | WRITE | CREATE | EXCLUSIVE | TRUNCATE | APPEND) != 0 {
        return Err(wrong(format!("the flags {flags:#x} are unknown")));
    }
    let has = |flag| flags & flag != 0;
    Ok(How {
        read: has(READ),
        write: has(WRITE),
        create: has(CREATE),
        exclusive: has(EXCLUSIVE),
        truncate: has(TRUNCATE),
        append: has(APPEND),
    })
}

// ---------------------------------------------------------------------------
// The bucket
// ---------------------------------------------------------------------------

/// Connects.
///
/// # Safety
/// See the header. Here and below: a pointer is null or points to what the header says, for as
/// long as the call takes.
#[no_mangle]
pub unsafe extern "C" fn kiseki_open(
    with: *const KisekiOptions,
    handle_out: *mut *mut KisekiHandle,
) -> KisekiStatus {
    // SAFETY: as the caller says. `handle_out` is asked before it is written.
    told(unsafe {
        there(handle_out, "handle_out").and_then(|()| {
            handle_out.write(std::ptr::null_mut());
            let files = Files::open(&options(with)?)?;
            handle_out.write(Box::into_raw(Box::new(KisekiHandle(files))));
            Ok(())
        })
    })
}

/// Ends the connection, if no file is open.
///
/// # Safety
/// `handle` is null or from [`kiseki_open`], nobody else uses it, and after `Ok` nobody will.
#[no_mangle]
pub unsafe extern "C" fn kiseki_close(handle: *mut KisekiHandle) -> KisekiStatus {
    // SAFETY: as the caller says. It is freed only if it was closed, which it is once.
    told(unsafe {
        of(handle, "the handle")
            .and_then(|it| it.0.close())
            .map(|()| drop(Box::from_raw(handle)))
    })
}

/// Reads from a file by its name.
///
/// # Safety
/// As [`kiseki_open`]. `buf` has room for `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn kiseki_read(
    handle: *mut KisekiHandle,
    path: *const c_char,
    offset: u64,
    buf: *mut u8,
    buf_len: u64,
    bytes_read: *mut u64,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe {
        read_into((buf, buf_len), bytes_read, || {
            let files = &of(handle, "the handle")?.0;
            let path = text(path, "the path")?;
            let read = How {
                read: true,
                ..How::default()
            };
            Ok((files.open_file(path, read)?, offset))
        })
    })
}

/// Puts `part` at `at` into a buffer, or as much of it as there is room for, whatever a node sent.
///
/// # Safety
/// `buf` has room for `len` bytes, and `part` is somewhere else.
unsafe fn copy_into((buf, len): (*mut u8, usize), at: usize, part: &[u8]) {
    let part = &part[..part.len().min(len.saturating_sub(at))];
    if !part.is_empty() {
        // SAFETY: `at + part.len()` is at most `len`, and the caller says the rest.
        unsafe { std::ptr::copy_nonoverlapping(part.as_ptr(), buf.add(at), part.len()) };
    }
}

/// Reads from what `file` gives into the caller's buffer.
///
/// # Safety
/// As [`kiseki_read`].
unsafe fn read_into<F: std::borrow::Borrow<OpenFile>>(
    (buf, buf_len): (*mut u8, u64),
    bytes_read: *mut u64,
    file: impl FnOnce() -> Result<(F, u64), Failure>,
) -> Result<(), Failure> {
    // SAFETY: it asks whether it is null first.
    if unsafe { kiseki_ffi_write_u64_out(bytes_read, 0) } != KisekiStatus::Ok {
        return Err(wrong("bytes_read is NULL"));
    }
    let len = length(buf.cast_const(), buf_len, "buf")?;
    let (file, offset) = file()?;
    let read = file.borrow().read(offset, len, |at, part| {
        // SAFETY: the buffer is the caller's, not of this library, and has `len` bytes.
        unsafe { copy_into((buf, len), at, part) };
    })?;
    // SAFETY: it was written before.
    unsafe { kiseki_ffi_write_u64_out(bytes_read, read.min(len) as u64) };
    Ok(())
}

/// Writes to a file by its name, and stores it.
///
/// # Safety
/// As [`kiseki_open`]. `data` has `data_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn kiseki_write(
    handle: *mut KisekiHandle,
    path: *const c_char,
    offset: u64,
    data: *const u8,
    data_len: u64,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe {
        of(handle, "the handle").and_then(|it| {
            let (path, data) = (text(path, "the path")?, bytes(data, data_len)?);
            it.0.store(path, Some(offset), data)
        })
    })
}

/// What is at a path.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_stat(
    handle: *mut KisekiHandle,
    path: *const c_char,
    stat_out: *mut KisekiStat,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe {
        put_stat(stat_out, || {
            let files = &of(handle, "the handle")?.0;
            files.stat(text(path, "the path")?)
        })
    })
}

/// What is in a directory.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_list(
    handle: *mut KisekiHandle,
    path: *const c_char,
    list_out: *mut *mut KisekiList,
) -> KisekiStatus {
    // SAFETY: as the caller says. `list_out` is asked before it is written.
    told(unsafe {
        there(list_out, "list_out").and_then(|()| {
            list_out.write(std::ptr::null_mut());
            let files = &of(handle, "the handle")?.0;
            let path = text(path, "the path")?;
            let mut entries = Vec::new();
            for entry in files.list(path)? {
                let name = CString::new(entry.name.as_bytes()).map_err(|_| {
                    let why = format!("list {path:?}: {:?} cannot be a name in C", entry.name);
                    Failure::new(libc::EILSEQ, why)
                })?;
                entries.push((name, number_of(entry.kind)));
            }
            let list = Box::new(KisekiList { entries, next: 0 });
            list_out.write(Box::into_raw(list));
            Ok(())
        })
    })
}

/// The next name of a list, or null after the last.
///
/// # Safety
/// `list` is null or from [`kiseki_list`], and nobody else uses it. `kind_out` may be null.
#[no_mangle]
pub unsafe extern "C" fn kiseki_list_next(
    list: *mut KisekiList,
    kind_out: *mut u32,
) -> *const c_char {
    if there(list, "the list").is_err() {
        return std::ptr::null();
    }
    // SAFETY: as the caller says.
    let list = unsafe { &mut *list };
    let Some((name, kind)) = list.entries.get(list.next) else {
        return std::ptr::null();
    };
    list.next += 1;
    if !kind_out.is_null() {
        // SAFETY: as the caller says.
        unsafe { kind_out.write(*kind) };
    }
    name.as_ptr()
}

/// Frees a list and its names. Null is fine.
///
/// # Safety
/// `list` is null or from [`kiseki_list`], and nobody uses it or a name of it any more.
#[no_mangle]
pub unsafe extern "C" fn kiseki_list_free(list: *mut KisekiList) {
    if !list.is_null() {
        // SAFETY: as the caller says.
        drop(unsafe { Box::from_raw(list) });
    }
}

/// Does `what` with the path that C gives.
///
/// # Safety
/// As [`kiseki_open`].
unsafe fn with_path(
    handle: *mut KisekiHandle,
    path: *const c_char,
    what: impl FnOnce(&Files, &str) -> Result<(), Failure>,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe { of(handle, "the handle").and_then(|it| what(&it.0, text(path, "the path")?)) })
}

/// Makes a directory.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_mkdir(
    handle: *mut KisekiHandle,
    path: *const c_char,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    unsafe { with_path(handle, path, Files::mkdir) }
}

/// Removes an empty directory.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_rmdir(
    handle: *mut KisekiHandle,
    path: *const c_char,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    unsafe { with_path(handle, path, Files::rmdir) }
}

/// Removes a file.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_unlink(
    handle: *mut KisekiHandle,
    path: *const c_char,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    unsafe { with_path(handle, path, Files::unlink) }
}

/// Renames.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_rename(
    handle: *mut KisekiHandle,
    from: *const c_char,
    to: *const c_char,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    unsafe {
        with_path(handle, from, |files, from| {
            files.rename(from, text(to, "the new path")?)
        })
    }
}

/// Fetches a dataset into the cache. `timeout_secs` 0: as long as it takes.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_stage(
    handle: *mut KisekiHandle,
    path: *const c_char,
    timeout_secs: u32,
) -> KisekiStatus {
    let within = (timeout_secs != 0).then(|| Duration::from_secs(timeout_secs.into()));
    // SAFETY: as the caller says.
    unsafe { with_path(handle, path, |files, path| files.stage(path, within)) }
}

/// Gives up a dataset that was staged.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_release(
    handle: *mut KisekiHandle,
    path: *const c_char,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    unsafe { with_path(handle, path, Files::release) }
}

/// What the cache has done.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_cache_stats(
    handle: *mut KisekiHandle,
    stats_out: *mut KisekiCacheStats,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe {
        there(stats_out, "stats_out").and_then(|()| {
            let counted = of(handle, "the handle")?.0.counted()?;
            stats_out.write(KisekiCacheStats {
                l2_hits: counted.from_disk,
                misses: counted.from_server,
                bypasses: counted.aside,
                l2_bytes: counted.bytes,
                wipes: counted.wipes,
                ..KisekiCacheStats::default()
            });
            Ok(())
        })
    })
}

// ---------------------------------------------------------------------------
// A file
// ---------------------------------------------------------------------------

/// Opens a file.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_file_open(
    handle: *mut KisekiHandle,
    path: *const c_char,
    flags: u32,
    file_out: *mut *mut KisekiFile,
) -> KisekiStatus {
    // SAFETY: as the caller says. `file_out` is asked before it is written.
    told(unsafe {
        there(file_out, "file_out").and_then(|()| {
            file_out.write(std::ptr::null_mut());
            let files = &of(handle, "the handle")?.0;
            let file = files.open_file(text(path, "the path")?, how(flags)?)?;
            file_out.write(Box::into_raw(Box::new(KisekiFile(file))));
            Ok(())
        })
    })
}

/// Reads at an offset.
///
/// # Safety
/// As [`kiseki_read`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_file_read(
    file: *mut KisekiFile,
    offset: u64,
    buf: *mut u8,
    buf_len: u64,
    bytes_read: *mut u64,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe {
        read_into((buf, buf_len), bytes_read, || {
            Ok((&of(file, "the file")?.0, offset))
        })
    })
}

/// Writes at an offset. It is not stored yet.
///
/// # Safety
/// As [`kiseki_write`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_file_write(
    file: *mut KisekiFile,
    offset: u64,
    data: *const u8,
    data_len: u64,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe {
        of(file, "the file").and_then(|it| it.0.write(offset, bytes(data, data_len)?).map(drop))
    })
}

/// Cuts or extends a file.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_file_truncate(file: *mut KisekiFile, size: u64) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe { of(file, "the file").and_then(|it| it.0.set_size(size)) })
}

/// The file as it is now.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_file_stat(
    file: *mut KisekiFile,
    stat_out: *mut KisekiStat,
) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe { put_stat(stat_out, || of(file, "the file")?.0.stat()) })
}

/// Stores what was written.
///
/// # Safety
/// As [`kiseki_open`].
#[no_mangle]
pub unsafe extern "C" fn kiseki_fsync(file: *mut KisekiFile) -> KisekiStatus {
    // SAFETY: as the caller says.
    told(unsafe { of(file, "the file").and_then(|it| it.0.fsync()) })
}

/// Stores what was written, and closes the file. It is gone also if that fails.
///
/// # Safety
/// `file` is null or from [`kiseki_file_open`], and nobody uses it at the same time or later.
#[no_mangle]
pub unsafe extern "C" fn kiseki_file_close(file: *mut KisekiFile) -> KisekiStatus {
    told(there(file, "the file").and_then(|()| {
        // SAFETY: as the caller says.
        let file = unsafe { Box::from_raw(file) };
        file.0.close()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_put_behind_the_callers_buffer() {
        let mut buf = [0_u8; 8];
        for (at, part) in [(0, &b"ab"[..]), (2, b"cdefgh"), (4, b"x"), (9, b"x")] {
            // SAFETY: there are 8 bytes, and it is told of 4.
            unsafe { copy_into((buf.as_mut_ptr(), 4), at, part) };
        }
        assert_eq!(&buf, b"abcd\0\0\0\0");
    }
}
