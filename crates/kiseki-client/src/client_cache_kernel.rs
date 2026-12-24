//! Pure, `core`-only client-side L1/L2 chunk cache serving, metadata TTL
//! freshness, disconnect/crypto-shred wipe, capacity, mode clamping, and
//! dataset staging bounds kernel (`I-CC1..I-CC13`, `ADR-031`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_client_cache_kernel/`.

// Clippy allowances for this module. These `*_kernel.rs` modules exist solely
// to be captured as MIR and proven by Anneal (`verification/inplace_*`), so
// they are written for PROVABILITY, not concision. Each lint below asks for a
// rewrite that changes the captured MIR, which either breaks the existing
// `Proof.lean` or moves a proof obligation into a stdlib call the MIR model
// would have to assume rather than prove.
//
//   - `fn_params_excessive_bools`: kernel predicates take every policy input
//     explicitly as flat scalars; grouping them into a struct introduces
//     aggregate locals and field projections that Profile v1 models less
//     directly than scalars.
//
// Module-level rather than per-function: every item here is proof-shaped, so
// there is no ordinary code for a blanket allow to mask.
#![allow(clippy::fn_params_excessive_bools)]

/// `CacheMode::Pinned` code (`ADR-031`).
pub const CACHE_MODE_PINNED: u8 = 0;
/// `CacheMode::Organic` code (`ADR-031`).
pub const CACHE_MODE_ORGANIC: u8 = 1;
/// `CacheMode::Bypass` code (`ADR-031`).
pub const CACHE_MODE_BYPASS: u8 = 2;

/// `KeyHealth::Healthy` code (`I-CC12`).
pub const KEY_HEALTH_HEALTHY: u8 = 0;
/// `KeyHealth::Destroyed` code (`I-CC12`).
pub const KEY_HEALTH_DESTROYED: u8 = 1;
/// `KeyHealth::Unreachable` code (`I-CC12`).
pub const KEY_HEALTH_UNREACHABLE: u8 = 2;

/// Maximum recursive directory staging depth (`I-CC11`).
pub const MAX_STAGING_DEPTH_CEILING: u64 = 10;
/// Maximum files staged per dataset (`I-CC11`).
pub const MAX_STAGING_FILES_CEILING: u64 = 100_000;
/// L2 CRC32 trailer size in bytes (`I-CC13`).
pub const L2_CRC32_TRAILER_BYTES: u64 = 4;

/// `I-CC1`, `I-CC7`, `I-CC13`: Chunk cache-hit admissibility predicate.
#[must_use]
pub const fn can_serve_chunk_from_cache(
    mode_code: u8,
    hash_verified_at_fetch: bool,
    shred_detected: bool,
    crc_or_io_ok: bool,
) -> bool {
    (mode_code == CACHE_MODE_PINNED || mode_code == CACHE_MODE_ORGANIC)
        && hash_verified_at_fetch
        && !shred_detected
        && crc_or_io_ok
}

/// `I-CC3`, `I-CC5`: File-to-chunk-list metadata TTL freshness check.
#[must_use]
pub const fn metadata_entry_is_fresh(elapsed_ms: u64, ttl_ms: u64) -> bool {
    elapsed_ms <= ttl_ms
}

/// `I-CC6`: Fabric disconnect threshold wipe trigger (`elapsed > max_disconnect_secs`).
#[must_use]
pub const fn disconnect_requires_cache_wipe(elapsed_secs: u64, max_disconnect_secs: u64) -> bool {
    elapsed_secs > max_disconnect_secs
}

/// `I-CC12`: Key-health probe wipe trigger (`status == Destroyed (1)`).
#[must_use]
pub const fn key_health_requires_cache_wipe(key_health_code: u8) -> bool {
    key_health_code == KEY_HEALTH_DESTROYED
}

/// `I-CC12`, `I-CC6`: how long, in ms, a client may keep plaintext after it
/// last asked for a key state that came back healthy: the larger of
/// `key_health_interval_ms` and `max_disconnect_secs * 1000`, `u64::MAX` where
/// that does not fit. The larger, because a client that is cut off learns of
/// a shred only by its disconnect limit running out.
#[must_use]
pub const fn shred_detection_latency_bound_ms(
    key_health_interval_ms: u64,
    max_disconnect_secs: u64,
) -> u64 {
    if max_disconnect_secs <= u64::MAX / 1000 {
        let disc_ms = max_disconnect_secs * 1000;
        if disc_ms <= key_health_interval_ms {
            key_health_interval_ms
        } else {
            disc_ms
        }
    } else {
        u64::MAX
    }
}

/// `I-CC13`: Overflow-immune L2 capacity check accounting for the 4-byte CRC32
/// trailer (`current_bytes + data_len + 4 <= max_bytes`).
#[must_use]
pub const fn l2_entry_fits_capacity(current_bytes: u64, data_len: u64, max_bytes: u64) -> bool {
    if current_bytes > max_bytes {
        return false;
    }
    let rem = max_bytes - current_bytes;
    if rem < L2_CRC32_TRAILER_BYTES {
        return false;
    }
    data_len <= rem - L2_CRC32_TRAILER_BYTES
}

/// Overflow-immune L1 LRU eviction check (`current_bytes + data_len > max_bytes`).
#[must_use]
pub const fn l1_needs_eviction(current_bytes: u64, data_len: u64, max_bytes: u64) -> bool {
    if current_bytes > max_bytes {
        return true;
    }
    data_len > max_bytes - current_bytes
}

/// `I-CC9`: Policy allow-set membership predicate for `CacheMode` codes
/// (`0 = Pinned`, `1 = Organic`, `2 = Bypass`).
#[must_use]
pub const fn is_cache_mode_allowed(
    mode_code: u8,
    allow_pinned: bool,
    allow_organic: bool,
    allow_bypass: bool,
) -> bool {
    if mode_code == CACHE_MODE_PINNED {
        allow_pinned
    } else if mode_code == CACHE_MODE_ORGANIC {
        allow_organic
    } else if mode_code == CACHE_MODE_BYPASS {
        allow_bypass
    } else {
        false
    }
}

/// `I-CC9`, `I-CC10`: Effective session cache-mode resolver clamping a client's
/// requested mode against policy allow-flags (`0 = Pinned`, `1 = Organic`, `2 = Bypass`).
#[must_use]
pub const fn resolve_effective_cache_mode(
    cache_enabled: bool,
    requested_mode: u8,
    requested_allowed: bool,
    default_mode: u8,
    default_allowed: bool,
    allow_organic: bool,
) -> u8 {
    if !cache_enabled {
        CACHE_MODE_BYPASS
    } else if requested_allowed && requested_mode <= CACHE_MODE_BYPASS {
        requested_mode
    } else if default_allowed && default_mode <= CACHE_MODE_BYPASS {
        default_mode
    } else if allow_organic {
        CACHE_MODE_ORGANIC
    } else {
        CACHE_MODE_BYPASS
    }
}

/// `I-CC11`: Dataset staging recursion depth (`<= 10`) and file count (`<= 100,000`) gate.
#[must_use]
pub const fn staging_within_bounds(
    staging_enabled: bool,
    depth: u64,
    max_depth: u64,
    files_count: u64,
    max_files: u64,
) -> bool {
    staging_enabled
        && max_depth <= MAX_STAGING_DEPTH_CEILING
        && depth <= max_depth
        && max_files <= MAX_STAGING_FILES_CEILING
        && files_count <= max_files
}
