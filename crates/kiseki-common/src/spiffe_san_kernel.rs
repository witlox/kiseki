//! Pure, `core`-only SPIFFE SVID & canonical SAN URI validation, RFC 3986
//! unreserved percent-encoding rejection, single-tenant SAN uniqueness, and
//! native idempotency-key boundary kernel (`I-NG1`, `I-NG5`, `I-NG17`,
//! `I-NG21`, `I-Auth1`, `I-Auth3`).
//!
//! Shared across `kiseki-transport` and `kiseki-gateway` and formally verified
//! via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_spiffe_san_kernel/`.

/// Invalid hex-nibble sentinel returned by [`decode_hex_nibble`].
pub const HEX_NIBBLE_INVALID: u8 = 255;

/// Minimum native idempotency-key byte length (`I-NG1`, `I-NG5`).
pub const MIN_IDEMPOTENCY_KEY_BYTES: u64 = 1;

/// Maximum native idempotency-key byte length (`I-NG1`, `I-NG5`).
pub const MAX_IDEMPOTENCY_KEY_BYTES: u64 = 64;

/// `I-NG1`: Pure ASCII byte check (`b <= 0x7F`), blocking IDN homograph attacks.
#[must_use]
pub const fn is_ascii_byte(b: u8) -> bool {
    b <= 0x7F
}

/// `I-NG1`: ASCII-only AND already-lowercased check for URI scheme/authority bytes
/// (`b <= 0x7F` and not in `'A'..='Z'`).
#[must_use]
pub const fn is_ascii_lowercase_byte(b: u8) -> bool {
    if b > 0x7F {
        false
    } else {
        b < 65 || b > 90
    }
}

/// `I-NG1`: Hex nibble decoder (`'0'..='9' -> 0..=9`, `'A'..='F' | 'a'..='f' -> 10..=15`,
/// otherwise `255`).
#[must_use]
pub const fn decode_hex_nibble(byte: u8) -> u8 {
    if byte >= 48 && byte <= 57 {
        byte - 48
    } else if byte >= 65 && byte <= 70 {
        byte - 55
    } else if byte >= 97 && byte <= 102 {
        byte - 87
    } else {
        HEX_NIBBLE_INVALID
    }
}

/// `I-NG1`: RFC 3986 §2.3 unreserved byte membership
/// (`A-Z` / `a-z` / `0-9` / `-` / `.` / `_` / `~`).
#[must_use]
// clippy::if_same_then_else — the identical `true` arms are deliberate. Each
// range is a separate RFC 3986 §2.3 character class, and the branch chain is
// what the Anneal proof reasons over: it lowers to a `switchInt` cascade with
// one MIR basic block per class. Collapsing to `a || b || c` would lower to
// short-circuit operators instead, changing the captured MIR and invalidating
// `verification/inplace_spiffe_san_kernel/Proof.lean`. Keep the arms explicit.
#[allow(clippy::if_same_then_else)]
pub const fn is_rfc3986_unreserved_byte(b: u8) -> bool {
    if b >= 65 && b <= 90 {
        true
    } else if b >= 97 && b <= 122 {
        true
    } else if b >= 48 && b <= 57 {
        true
    } else {
        b == 45 || b == 46 || b == 95 || b == 126
    }
}

/// `I-NG1`: Admissibility predicate for a decoded `%HH` percent-encoded byte:
/// both nibbles must be valid (`< 16`) and the decoded byte must NOT belong to
/// the RFC 3986 unreserved set (unreserved bytes already have a canonical form).
#[must_use]
pub const fn decoded_percent_byte_admissible(
    hi_nibble: u8,
    lo_nibble: u8,
    decoded_is_unreserved: bool,
) -> bool {
    hi_nibble < 16 && lo_nibble < 16 && !decoded_is_unreserved
}

/// `I-NG21`: Cert SAN URI uniqueness check — exactly one SAN URI on the client
/// mTLS certificate must match `spiffe://kiseki/tenant/<org_id>`.
#[must_use]
pub const fn tenant_san_count_unique(matching_tenant_sans: u32) -> bool {
    matching_tenant_sans == 1
}

/// `I-NG1`, `I-NG5`: Native write `idempotency_key` length gate (`1..=64` bytes).
#[must_use]
pub const fn idempotency_key_len_valid(len: u64) -> bool {
    len >= MIN_IDEMPOTENCY_KEY_BYTES && len <= MAX_IDEMPOTENCY_KEY_BYTES
}

/// `I-Auth1`, `I-Auth3`: Structural SPIFFE URI non-empty trust-domain and path check.
#[must_use]
pub const fn spiffe_domain_and_path_nonempty(domain_len: u64, nonempty_path_segments: u64) -> bool {
    domain_len > 0 && nonempty_path_segments > 0
}

/// `I-Auth1` (D32a, D38b S3a): a fabric certificate's node identity binds to
/// a Raft voter only when exactly one voter carries it, and an IP identity
/// is refused in production.
#[must_use]
pub const fn fabric_binding_admitted(
    matching_voters: u32,
    identity_is_ip: bool,
    production: bool,
) -> bool {
    matching_voters == 1 && !(identity_is_ip && production)
}
