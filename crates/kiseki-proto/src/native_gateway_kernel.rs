//! Pure, `core`-only ADR-042 native gateway data-service admission,
//! `TrustedCompute` dual-flag guard, streaming thresholds, pre-allocation
//! stream cap, fencing-before-dedup ordering, drain-quiesce lease check,
//! single-`first`-frame stream automaton, monotonic inode allocation,
//! `NodeBindings` drain consistency, and CXI 4-gate pre-decode DoS kernel
//! (`I-NG6c`, `I-NG9`, `I-NG11`, `I-NG12`, `I-NG14`, `I-NG18`, `I-NG19`,
//! `I-NG22`, `I-NG24`, `I-NG26`, `I-NG28`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_native_gateway_kernel/`.

/// Per-stream payload ceiling before multipart is required (`I-NG9`: 64 MiB).
pub const MAX_SINGLE_STREAM_BYTES: u64 = 67_108_864;

/// CXI attestation total envelope size cap (`I-NG26`: 16 KiB).
pub const CXI_MAX_ENVELOPE_BYTES: u32 = 16_384;
/// CXI attestation DER cert-chain size cap (`I-NG26`: 8 KiB).
pub const CXI_MAX_CERT_CHAIN_BYTES: u32 = 8_192;
/// CXI attestation ECDSA-P256 signature size cap (`I-NG26`: 128 B).
pub const CXI_MAX_SIGNATURE_BYTES: u32 = 128;

/// `I-NG6c`: `TrustedCompute` namespace configuration requires
/// `crypto_shred_policy = best_effort` in the same operation.
#[must_use]
pub const fn trusted_compute_config_admissible(
    is_trusted_compute: bool,
    is_best_effort_shred: bool,
) -> bool {
    !is_trusted_compute || is_best_effort_shred
}

/// `I-NG9`: Write RPC transport tier classifier
/// (`0 = Unary`, `1 = Streaming`, `2 = MultipartRequired`).
#[must_use]
pub const fn classify_write_rpc_mode(payload_bytes: u64, inline_threshold_bytes: u64) -> u8 {
    if payload_bytes <= inline_threshold_bytes {
        0
    } else if payload_bytes <= MAX_SINGLE_STREAM_BYTES {
        1
    } else {
        2
    }
}

/// `I-NG11`: Atomic per-tenant in-flight streaming write cap checked at the
/// proto-handler boundary BEFORE staging buffer allocation.
#[must_use]
pub const fn stream_open_admitted(active_tenant_streams: u64, max_streams_per_tenant: u64) -> bool {
    active_tenant_streams < max_streams_per_tenant
}

/// `I-NG12`, `I-NG18`: Fencing-token validation ordered STRICTLY BEFORE
/// idempotency dedup lookup (`0 = ExecuteFresh`, `1 = ReplayDedup`,
/// `2 = RejectLeaseFenced`).
///
/// A stale fencing token is rejected (`2`) even when `in_dedup_table` is `true`. A write that
/// names no lease presents 0, which is never a token (ADR-042 §9.1): it is not fenced.
#[must_use]
pub const fn fenced_write_check_order(
    has_lease: bool,
    current_fencing_token: u64,
    presented_fencing_token: u64,
    in_dedup_table: bool,
) -> u8 {
    let token_ok = presented_fencing_token == 0
        || (has_lease && presented_fencing_token == current_fencing_token);
    if !token_ok {
        2
    } else if in_dedup_table {
        1
    } else {
        0
    }
}

/// `I-NG14`: Drain-aware `AcquireLease` gate. On a draining node, new leases
/// are accepted iff `ttl_ms <= quiesce_remaining_ms` (and `quiesce_remaining_ms > 0`).
#[must_use]
pub const fn lease_acquire_on_node_allowed(
    is_node_draining: bool,
    ttl_ms: u64,
    quiesce_remaining_ms: u64,
) -> bool {
    if !is_node_draining {
        true
    } else {
        quiesce_remaining_ms > 0 && ttl_ms <= quiesce_remaining_ms
    }
}

/// `I-NG19`: Per-tenant `workflow_ref` write attribution policy
/// (`0 = UseProvided`, `1 = SubstituteUnattributed`, `2 = RejectRequired`).
#[must_use]
pub const fn workflow_ref_write_policy_outcome(
    workflow_ref_present: bool,
    required_for_writes: bool,
) -> u8 {
    if workflow_ref_present {
        0
    } else if required_for_writes {
        2
    } else {
        1
    }
}

/// `I-NG24`: Single-`first`-frame streaming RPC automaton
/// (states: `0 = Uninit`, `1 = Active`, `2 = Committed`, `3 = AbortedError`;
/// frames: `0 = First`, `1 = Data`, `2 = Commit`).
///
/// Repeated `First` frames or `Data`/`Commit` frames before `First` transition
/// deterministically to `3 = AbortedError`.
#[must_use]
pub const fn stream_frame_transition(state_code: u8, frame_kind: u8) -> u8 {
    if state_code == 0 {
        if frame_kind == 0 {
            1
        } else {
            3
        }
    } else if state_code == 1 {
        if frame_kind == 1 {
            1
        } else if frame_kind == 2 {
            2
        } else {
            3
        }
    } else {
        3
    }
}

/// `I-NG22`: Never-reused monotonic 64-bit inode counter step (`0` on exhaustion).
#[must_use]
pub const fn next_monotonic_inode(last_allocated_inode: u64) -> u64 {
    if last_allocated_inode < u64::MAX {
        last_allocated_inode + 1
    } else {
        0
    }
}

/// `I-NG28`: `NodeBindings` state-vs-bindings consistency predicate
/// (`0 = Active`, `1 = Degraded`, `2 = Draining`, `3 = Failed`, `4 = Evicted`).
#[must_use]
pub const fn node_bindings_state_consistent(
    node_state_code: u8,
    bindings_empty: bool,
    all_have_drain_state: bool,
    none_have_drain_state: bool,
) -> bool {
    if node_state_code == 3 || node_state_code == 4 {
        bindings_empty
    } else if node_state_code == 2 {
        !bindings_empty && all_have_drain_state
    } else if node_state_code == 0 || node_state_code == 1 {
        !bindings_empty && none_have_drain_state
    } else {
        false
    }
}

/// `I-NG26`: CXI binding 4-gate pre-decode DoS limiter (per-source rate cap,
/// `16 KiB` / `8 KiB` / `128 B` envelope size caps, failure cooldown, and
/// bounded ECDSA verification queue depth).
#[must_use]
pub const fn cxi_pre_decode_dos_admitted(
    rate_this_window: u32,
    max_rate_per_source: u32,
    total_bytes: u32,
    cert_chain_bytes: u32,
    sig_bytes: u32,
    in_cooldown: bool,
    verify_queue_depth: u32,
    verify_queue_cap: u32,
) -> bool {
    !in_cooldown
        && rate_this_window < max_rate_per_source
        && total_bytes <= CXI_MAX_ENVELOPE_BYTES
        && cert_chain_bytes <= CXI_MAX_CERT_CHAIN_BYTES
        && sig_bytes <= CXI_MAX_SIGNATURE_BYTES
        && verify_queue_depth < verify_queue_cap
}

/// `I-NG22`: whether stepping a counter at `last_allocated_inode` with
/// [`next_monotonic_inode`] avoids its `0`-on-exhaustion branch
/// (`last < u64::MAX`). The FUSE client passes its *next* inode (not yet
/// handed out), hands that inode out, and steps the counter; it refuses
/// the allocation when this is `false`, so `u64::MAX` is never handed out
/// and the counter never wraps (Phase 19a).
#[must_use]
pub const fn inode_successor_exists(last_allocated_inode: u64) -> bool {
    last_allocated_inode < u64::MAX
}
