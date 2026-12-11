//! Profile v2 whole-crate verification of:
//! 1. `unsafe extern "C"` C-FFI out-pointer safety (`kiseki_ffi_write_u64_out`),
//!    mirroring the `is_null()` + raw-pointer store pattern in
//!    `crates/kiseki-client/src/ffi.rs` (`kiseki_open`, `kiseki_stat`, `kiseki_cache_stats`).
//! 2. Overflow-hardened block extent adjacency (`extent_is_adjacent_before_checked`),
//!    fixing the unchecked `self.offset + self.length` addition in
//!    `crates/kiseki-block/src/extent.rs:26-34`.
//! 3. Spec-compliant `I-D3` SMART wear & sector auto-evacuation
//!    (`should_auto_evacuate_spec_id3`), contrasting `I-D3`'s strict `wear > 90`
//!    (`specs/invariants.md`, `specs/architecture/enforcement-map.md`, `ADR-024`)
//!    against `crates/kiseki-chunk/src/device.rs:173`'s `wear >= 90`.

/// C-ABI status codes mirroring `kiseki_client::ffi::KisekiStatus`
/// (`crates/kiseki-client/src/ffi.rs:39-56`).
#[repr(C)]
pub enum KisekiFfiStatus {
    Ok = 0,
    InvalidArgument = 4,
}

/// Write a 64-bit result word to a caller-provided C out-pointer after checking
/// for null, mirroring the `extern "C"` out-pointer discipline in
/// `crates/kiseki-client/src/ffi.rs`.
///
/// # Safety
///
/// Either `out_ptr` is null (`ptr.is_null()`), or `out_ptr` points to a live,
/// mutable, 8-byte-aligned allocation with at least 8 in-bounds bytes starting
/// at `out_ptr`'s byte offset.
#[no_mangle]
pub unsafe extern "C" fn kiseki_ffi_write_u64_out(
    out_ptr: *mut u64,
    value: u64,
) -> KisekiFfiStatus {
    if out_ptr.is_null() {
        return KisekiFfiStatus::InvalidArgument;
    }
    unsafe {
        *out_ptr = value;
    }
    KisekiFfiStatus::Ok
}

/// Overflow-hardened block extent adjacency (`off_a + len_a == off_b` over exact
/// mathematical integers without 64-bit addition overflow or wrap-around),
/// fixing `Extent::end` / `Extent::is_adjacent_before` in
/// `crates/kiseki-block/src/extent.rs:26-34`.
pub fn extent_is_adjacent_before_checked(off_a: u64, len_a: u64, off_b: u64) -> bool {
    if off_b < off_a {
        return false;
    }
    (off_b - off_a) == len_a
}

/// Spec-faithful `I-D3` device auto-evacuation predicate (`specs/invariants.md` I-D3,
/// `specs/architecture/enforcement-map.md`, `ADR-024`):
/// - SSD: SMART wear strictly `> 90%` (whereas `device.rs:173` uses `>= 90`)
/// - HDD: reallocated sectors strictly `> 100`
pub fn should_auto_evacuate_spec_id3(
    has_wear: bool,
    wear_pct: u8,
    has_sectors: bool,
    reallocated_sectors: u32,
) -> bool {
    if has_wear && wear_pct > 90 {
        return true;
    }
    if has_sectors && reallocated_sectors > 100 {
        return true;
    }
    false
}
