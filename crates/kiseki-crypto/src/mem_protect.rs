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
/// Also marks the region with `MADV_DONTDUMP` to exclude it from core
/// dumps. Returns whether every page of the region is locked; on failure
/// no page is left counted for this call.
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
    if !ok {
        for page in taken {
            release(&mut held, page, ps);
        }
    }
    drop(held);

    // MADV_DONTDUMP: exclude from core dumps (Linux 3.4+).
    // On macOS this is a no-op (no MADV_DONTDUMP equivalent).
    #[cfg(target_os = "linux")]
    {
        // SAFETY: same memory region, valid for len bytes.
        unsafe {
            libc::madvise(ptr as *mut libc::c_void, len, libc::MADV_DONTDUMP);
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
}
