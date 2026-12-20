//! Pure, `core`-only pNFS security posture, Data Server (DS) opcode allowlist,
//! `fh4` handle expiry & whole-segment validation, active-node stripe
//! eligibility, and full-coverage layout cache-hit kernel (`I-PN1`, `I-PN4`,
//! `I-PN6`, `I-PN7`, `I-PN8`, `ADR-038`, `ADR-039`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_pnfs_security_kernel/`.

/// `NfsTransport::Tls` startup outcome (`I-PN7`).
pub const NFS_OUTCOME_TLS_OK: u8 = 0;
/// `NfsTransport::Plaintext` audited downgrade outcome (`I-PN7`).
pub const NFS_OUTCOME_PLAINTEXT_OK: u8 = 1;
/// `NfsSecurityError::PartialFlags` refusal (`I-PN7`).
pub const NFS_OUTCOME_ERR_PARTIAL_FLAGS: u8 = 2;
/// `NfsSecurityError::PlaintextMultiTenant` refusal (`I-PN7`).
pub const NFS_OUTCOME_ERR_MULTI_TENANT: u8 = 3;
/// `NfsSecurityError::TlsBundleMissing` refusal (`I-PN7`).
pub const NFS_OUTCOME_ERR_TLS_MISSING: u8 = 4;

/// Mandatory halved layout TTL in seconds when running in plaintext fallback (`I-PN7`).
pub const PLAINTEXT_HALVED_LAYOUT_TTL_SECS: u64 = 60;

/// `I-PN7`: Boot-time NFS security posture evaluator.
///
/// - Both `allow_plaintext_cfg` and `insecure_env_set`:
///   permitted iff `tenant_count <= 1` (`1 = PlaintextOk`), otherwise `3 = ErrMultiTenant`.
/// - Exactly one of the two flags set: `2 = ErrPartialFlags`.
/// - Neither flag set: `0 = TlsOk` iff `tls_bundle_present`, otherwise `4 = ErrTlsMissing`.
#[must_use]
pub const fn evaluate_nfs_security_outcome(
    allow_plaintext_cfg: bool,
    insecure_env_set: bool,
    tls_bundle_present: bool,
    tenant_count: u64,
) -> u8 {
    if allow_plaintext_cfg && insecure_env_set {
        if tenant_count > 1 {
            NFS_OUTCOME_ERR_MULTI_TENANT
        } else {
            NFS_OUTCOME_PLAINTEXT_OK
        }
    } else if allow_plaintext_cfg || insecure_env_set {
        NFS_OUTCOME_ERR_PARTIAL_FLAGS
    } else if tls_bundle_present {
        NFS_OUTCOME_TLS_OK
    } else {
        NFS_OUTCOME_ERR_TLS_MISSING
    }
}

/// `I-PN4`, `I-PN7`: Effective layout TTL in seconds (`60`s unconditionally in
/// plaintext fallback, `configured_ttl_secs` under TLS).
#[must_use]
pub const fn effective_nfs_layout_ttl_secs(
    is_plaintext_mode: bool,
    configured_ttl_secs: u64,
) -> u64 {
    if is_plaintext_mode {
        PLAINTEXT_HALVED_LAYOUT_TTL_SECS
    } else {
        configured_ttl_secs
    }
}

/// `I-PN7`: Strict RFC 8881 / RFC 8435 pNFS Data Server opcode allowlist:
/// `COMMIT (5)`, `GETATTR (9)`, `PUTFH (22)`, `READ (25)`, `WRITE (38)`,
/// `EXCHANGE_ID (42)`, `CREATE_SESSION (43)`, `DESTROY_SESSION (44)`,
/// `SEQUENCE (53)`, `DESTROY_CLIENTID (57)`, `RECLAIM_COMPLETE (58)`.
/// All MDS-only opcodes (`OPEN`, `CREATE`, `REMOVE`, `RENAME`, `LAYOUTGET`, etc.)
/// return `false` (`NFS4ERR_NOTSUPP`).
#[must_use]
pub const fn is_allowed_ds_opcode(opcode: u32) -> bool {
    opcode == 5
        || opcode == 9
        || opcode == 22
        || opcode == 25
        || opcode == 38
        || opcode == 42
        || opcode == 43
        || opcode == 44
        || opcode == 53
        || opcode == 57
        || opcode == 58
}

/// `I-PN1`, `ADR-039`: Data Server `fh4` file-handle admissibility predicate.
/// Valid iff not recalled/revoked, constant-time HMAC matches, `expiry_ms > now_ms`,
/// and `stripe_index == 0` (whole-segment file handle).
#[must_use]
pub const fn pnfs_fh_valid_on_ds(
    is_revoked: bool,
    mac_matches: bool,
    expiry_ms: u64,
    now_ms: u64,
    stripe_index: u32,
) -> bool {
    !is_revoked && mac_matches && expiry_ms > now_ms && stripe_index == 0
}

/// `I-PN6`: Storage node eligibility for newly issued pNFS layout mirrors
/// (`0 = Active`, `1 = Degraded`; `Draining (2)`, `Failed (3)`, `Evicted (4)`
/// and nodes outside the namespace's `active_node_set` are excluded).
#[must_use]
pub const fn node_eligible_for_new_layout(
    in_namespace_active_set: bool,
    node_state_code: u8,
) -> bool {
    in_namespace_active_set && (node_state_code == 0 || node_state_code == 1)
}

/// `I-PN8`: Full-segment-coverage check for MDS layout cache hits.
///
/// Treats `req_length == 0` as a 1-byte probe at `req_offset`, and uses
/// saturating 64-bit end calculation matching RFC 5661 §18.43.1 `u64::MAX`
/// ("to end of file").
#[must_use]
pub const fn layout_segment_covers_request(
    first_offset: u64,
    last_offset: u64,
    last_length: u64,
    req_offset: u64,
    req_length: u64,
) -> bool {
    if first_offset > req_offset {
        return false;
    }
    let eff_len = if req_length >= 1 { req_length } else { 1 };
    let layout_end = if last_offset <= u64::MAX - last_length {
        last_offset + last_length
    } else {
        u64::MAX
    };
    let probe_end = if req_offset <= u64::MAX - eff_len {
        req_offset + eff_len
    } else {
        u64::MAX
    };
    layout_end >= probe_end
}

/// `I-PN4`, `I-PN8`: MDS layout cache-hit validity combining TTL freshness
/// (`now_ms < saturating_add(issued_at_ms, ttl_ms)`) with full segment coverage.
#[must_use]
pub const fn layout_cache_hit_valid(
    now_ms: u64,
    issued_at_ms: u64,
    ttl_ms: u64,
    segment_covers: bool,
) -> bool {
    let exp = if issued_at_ms <= u64::MAX - ttl_ms {
        issued_at_ms + ttl_ms
    } else {
        u64::MAX
    };
    now_ms < exp && segment_covers
}

/// `I-PN1`, `ADR-039`: Data Server admissibility for a legacy per-stripe
/// `fh4` (`stripe_index > 0`, issued by pre-15c.9 layouts that a client may
/// still cache). Valid iff not recalled/revoked, constant-time HMAC matches,
/// and `expiry_ms > now_ms`. The whole-segment rule, which also requires
/// `stripe_index == 0`, is [`pnfs_fh_valid_on_ds`]; the DS classifies a
/// handle's shape once and applies exactly one of the two.
#[must_use]
pub const fn pnfs_fh_valid_on_ds_legacy_stripe(
    is_revoked: bool,
    mac_matches: bool,
    expiry_ms: u64,
    now_ms: u64,
) -> bool {
    !is_revoked && mac_matches && expiry_ms > now_ms
}
