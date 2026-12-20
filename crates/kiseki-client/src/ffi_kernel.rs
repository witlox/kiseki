//! Pure, zero-dependency C-FFI status, `#[repr(C)]` stats layout, and raw
//! pointer/slice boundary kernel (`ADR-043`) shared by [`crate::ffi`].
//!
//! Verified in place under Anneal Profile v2 (`SelectedUnitsTheoremV2` +
//! `SpecsV2` `foreign_entry_contracts`) in
//! `verification/inplace_client_ffi_kernel/` with zero code duplication.

/// Status codes returned by Kiseki C FFI functions (`ADR-043`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KisekiStatus {
    /// Operation succeeded.
    Ok = 0,
    /// File or object not found.
    NotFound = 1,
    /// Permission denied.
    PermissionDenied = 2,
    /// I/O error.
    IoError = 3,
    /// Invalid argument (e.g., null pointer or invalid UTF-8).
    InvalidArgument = 4,
    /// Client not connected.
    NotConnected = 5,
    /// Operation timed out.
    TimedOut = 6,
}

/// Cache statistics returned via C FFI (`ADR-043`: 10 contiguous `u64` fields = 80 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KisekiCacheStats {
    /// Total L1 in-memory cache hits.
    pub l1_hits: u64,
    /// Total L2 NVMe/disk cache hits.
    pub l2_hits: u64,
    /// Total cache misses across L1 and L2.
    pub misses: u64,
    /// Total reads bypassing the client cache.
    pub bypasses: u64,
    /// Total cache I/O or CRC validation errors.
    pub errors: u64,
    /// Current live bytes resident in L1.
    pub l1_bytes: u64,
    /// Current live bytes resident in L2.
    pub l2_bytes: u64,
    /// Total metadata cache hits.
    pub meta_hits: u64,
    /// Total metadata cache misses.
    pub meta_misses: u64,
    /// Total crypto-shred or disconnect cache wipes executed.
    pub wipes: u64,
}

/// Validate and write a 64-bit unsigned integer to a C caller's output pointer.
///
/// # Safety
///
/// Either `out_ptr` is null (`out_ptr.is_null()`, in which case this function
/// returns [`KisekiStatus::InvalidArgument`] without dereferencing), or
/// `out_ptr` points to 8 in-bounds, 8-byte-aligned bytes of a live, mutable
/// allocation.
#[no_mangle]
pub unsafe extern "C" fn kiseki_ffi_write_u64_out(out_ptr: *mut u64, value: u64) -> KisekiStatus {
    if out_ptr.is_null() {
        return KisekiStatus::InvalidArgument;
    }
    // SAFETY: Caller contract guarantees non-null `out_ptr` is aligned, live,
    // mutable, and has 8 writable bytes.
    unsafe {
        *out_ptr = value;
    }
    KisekiStatus::Ok
}

/// Validate that a mandatory C-FFI handle, C-string, or struct pointer is non-null.
///
/// Shared across `kiseki_open`, `kiseki_close`, `kiseki_read`, `kiseki_write`,
/// `kiseki_stat`, `kiseki_stage`, `kiseki_release`, and `kiseki_cache_stats`.
///
/// # Safety
///
/// `ptr` is either C `NULL` or points within (or one-past-end of) a live caller
/// allocation. This function never dereferences `ptr`.
#[no_mangle]
pub unsafe extern "C" fn kiseki_ffi_check_nonnull(ptr: *const u8) -> KisekiStatus {
    if ptr.is_null() {
        KisekiStatus::InvalidArgument
    } else {
        KisekiStatus::Ok
    }
}

/// Validate a C-FFI `(buf, len)` byte-slice boundary (`kiseki_read`, `kiseki_write`).
///
/// A zero-length transfer (`len == 0`) is permitted without dereferencing `buf`;
/// any positive length (`len > 0`) requires a non-null `buf` pointer.
///
/// # Safety
///
/// When `len > 0`, `buf` is either C `NULL` (rejected with
/// [`KisekiStatus::InvalidArgument`]) or points into a live caller allocation
/// with at least `len` bytes in bounds from `buf` (the theorem's
/// `FfiSliceSafetyPre`). A caller outside that precondition is outside the
/// theorem. This function never dereferences `buf`.
#[no_mangle]
pub unsafe extern "C" fn kiseki_ffi_check_slice_ptr(buf: *const u8, len: u64) -> KisekiStatus {
    if len > 0 && buf.is_null() {
        KisekiStatus::InvalidArgument
    } else {
        KisekiStatus::Ok
    }
}
