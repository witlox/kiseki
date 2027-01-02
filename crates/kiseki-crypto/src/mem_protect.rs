//! Memory protection for key material (I-K8).
//!
//! Provides `mlock` (prevent swap) and `MADV_DONTDUMP` (exclude from
//! core dumps) for pages containing key material. Failure to lock is
//! logged but not fatal — `RLIMIT_MEMLOCK` may be insufficient in
//! containerized deployments.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Lock holders per page. `mlock` and `munlock` act on whole pages and the
/// kernel does not count them, so two secrets sharing a page would unlock
/// each other: the first `munlock` unlocked the page under the second
/// (review of PR #502, 2026-12-21). The kernel lock is taken when a page
/// gains its first holder and released when it loses its last.
fn holders() -> &'static Mutex<HashMap<usize, usize>> {
    static HOLDERS: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    HOLDERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Set `RLIMIT_CORE` to 0.
#[cfg(target_os = "linux")]
pub(crate) fn disable_core_dumps() -> std::io::Result<()> {
    let zero = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid `rlimit`, which the kernel only reads.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, std::ptr::from_ref(&zero)) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn disable_core_dumps() -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether the kernel would write a core file of this process.
#[cfg(target_os = "linux")]
pub(crate) fn dumps_core() -> bool {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid `rlimit`, which the kernel only writes.
    let asked = unsafe { libc::getrlimit(libc::RLIMIT_CORE, std::ptr::from_mut(&mut now)) };
    asked == 0 && now.rlim_cur != 0
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn dumps_core() -> bool {
    false
}

/// Whether other programs of this process's user may attach to it and read its memory.
#[cfg(target_os = "linux")]
pub(crate) fn set_readable(readable: bool) -> std::io::Result<()> {
    // SAFETY: takes a number, and reads and writes no memory.
    if unsafe {
        libc::prctl(
            libc::PR_SET_DUMPABLE,
            libc::c_ulong::from(readable),
            0,
            0,
            0,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn set_readable(_readable: bool) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// As [`set_readable`] left it.
#[cfg(target_os = "linux")]
pub(crate) fn is_readable() -> bool {
    // SAFETY: takes no argument, and reads and writes no memory.
    unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) == 1 }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_readable() -> bool {
    false
}

fn page_size() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: sysconf has no preconditions.
        let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(n).ok().filter(|&n| n > 0).unwrap_or(4096)
    })
}

/// The page-aligned starts of the pages `[ptr, ptr + len)` touches.
fn pages(ptr: *const u8, len: usize) -> impl Iterator<Item = usize> {
    let ps = page_size();
    let start = (ptr as usize) & !(ps - 1);
    let end = (ptr as usize).saturating_add(len.max(1));
    (start..end).step_by(ps)
}

/// Lock a memory region to prevent it from being swapped to disk.
///
/// Also marks the region's pages `MADV_DONTDUMP` to exclude them from
/// core dumps. Returns whether every page of the region is both locked and
/// marked; on failure no page is left counted for this call.
///
/// # Safety
///
/// The `ptr` must be a valid pointer to `len` bytes of allocated memory
/// that remains valid for the duration of the lock. The caller must call
/// [`munlock`] with the same range, and only if this returned `true`.
pub(crate) unsafe fn mlock(ptr: *const u8, len: usize) -> bool {
    let ps = page_size();
    let mut held = holders()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut taken = Vec::new();
    let mut ok = true;
    for page in pages(ptr, len) {
        let count = held.entry(page).or_insert(0);
        if *count == 0 {
            // SAFETY: the caller guarantees `[ptr, ptr + len)` is valid, and
            // `page` is the start of a page that range touches.
            if unsafe { libc::mlock(page as *const libc::c_void, ps) } != 0 {
                held.remove(&page);
                ok = false;
                break;
            }
        }
        *held.get_mut(&page).expect("just inserted") += 1;
        taken.push(page);
    }
    // MADV_DONTDUMP: exclude the pages from core dumps (Linux 3.4+). The
    // address must be page-aligned, so the whole pages are marked, not the
    // secret's own bytes (which failed with EINVAL: review of the I-T3
    // build). A page that cannot be marked counts as not locked. The mark
    // is not undone on release; neighbours on the page stay excluded too.
    // On macOS this is a no-op (no MADV_DONTDUMP equivalent).
    #[cfg(target_os = "linux")]
    if ok {
        for &page in &taken {
            // SAFETY: `page` starts a page the caller's valid range touches.
            if unsafe { libc::madvise(page as *mut libc::c_void, ps, libc::MADV_DONTDUMP) } != 0 {
                ok = false;
                break;
            }
        }
    }
    if !ok {
        for page in taken {
            release(&mut held, page, ps);
        }
    }
    ok
}

fn release(held: &mut HashMap<usize, usize>, page: usize, ps: usize) {
    if let Some(count) = held.get_mut(&page) {
        *count -= 1;
        if *count == 0 {
            held.remove(&page);
            // SAFETY: the page was locked by `mlock` above and is unlocked
            // once, when its last holder releases it.
            unsafe {
                libc::munlock(page as *const libc::c_void, ps);
            }
        }
    }
}

/// Release a region locked by [`mlock`]. A page is unlocked only when no
/// other locked secret still lies in it.
///
/// # Safety
///
/// Same requirements as [`mlock`], and `mlock` returned `true` for this
/// range.
pub(crate) unsafe fn munlock(ptr: *const u8, len: usize) {
    let ps = page_size();
    let mut held = holders()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for page in pages(ptr, len) {
        release(&mut held, page, ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kilobytes this process has locked, from `/proc/self/status`. Nextest
    /// runs each test in its own process, so no other test's locks count.
    fn vm_lck_kb() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .expect("procfs")
            .lines()
            .find_map(|l| l.strip_prefix("VmLck:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .expect("VmLck")
    }

    /// Review of PR #502: `munlock` is per page and not reference-counted,
    /// so dropping one secret unlocked any other secret on its page. Two
    /// secrets in one page: releasing the first keeps the page locked.
    #[test]
    #[cfg(target_os = "linux")]
    fn releasing_one_secret_keeps_its_page_neighbour_locked() {
        let page = vec![0u8; 8192];
        let base = page.as_ptr().wrapping_add(page.as_ptr().align_offset(4096));
        let (a, b) = (base, base.wrapping_add(64));
        // SAFETY: both ranges are inside `page`, which outlives the locks.
        let locked = unsafe { mlock(a, 32) && mlock(b, 32) };
        assert!(locked, "mlock failed: RLIMIT_MEMLOCK too low for this test");
        assert!(vm_lck_kb() >= 4, "two locks hold the page");
        // SAFETY: as above.
        unsafe { munlock(a, 32) };
        assert!(vm_lck_kb() >= 4, "the second secret's page was unlocked");
        // SAFETY: as above.
        unsafe { munlock(b, 32) };
        assert_eq!(vm_lck_kb(), 0, "the last release unlocks the page");
    }

    /// Whether the mapping holding `addr` is marked `MADV_DONTDUMP` (`dd`).
    fn dont_dump(addr: usize) -> bool {
        let smaps = std::fs::read_to_string("/proc/self/smaps").expect("procfs");
        let mut inside = false;
        for line in smaps.lines() {
            if let Some((range, _)) = line.split_once(' ') {
                if let Some((lo, hi)) = range.split_once('-') {
                    if let (Ok(lo), Ok(hi)) =
                        (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16))
                    {
                        inside = lo <= addr && addr < hi;
                        continue;
                    }
                }
            }
            if inside {
                if let Some(flags) = line.strip_prefix("VmFlags:") {
                    return flags.split_whitespace().any(|f| f == "dd");
                }
            }
        }
        false
    }

    /// Review of the I-T3 build (M1): `madvise` needs a page-aligned
    /// address, so marking a 32-byte secret in place failed with `EINVAL`
    /// and the key was never excluded from dumps. A secret off a page
    /// boundary must still end up on a `dd` page.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_locked_secret_off_a_page_boundary_is_excluded_from_dumps() {
        let page = vec![0u8; 3 * 4096];
        let base = page.as_ptr().wrapping_add(page.as_ptr().align_offset(4096));
        let secret = base.wrapping_add(4096 + 100);
        assert!(!dont_dump(secret as usize), "the page starts dumpable");
        // SAFETY: the range is inside `page`, which outlives the lock.
        let locked = unsafe { mlock(secret, 32) };
        assert!(locked, "mlock failed: RLIMIT_MEMLOCK too low for this test");
        assert!(
            dont_dump(secret as usize),
            "the secret's page is still dumpable"
        );
        // SAFETY: as above.
        unsafe { munlock(secret, 32) };
    }
}
