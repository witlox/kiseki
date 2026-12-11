//! Pure, `core`-only FUSE wrapper safety-contract kernel (`I-FUSE-1`,
//! `I-FUSE-2`, `I-FUSE-3.1`, `I-FUSE-4`, `I-FUSE-7`, `I-FUSE-8`, `ADR-043`).
//!
//! Formally verified in place via Anneal (`lean-miri` Profile v1 `CrateTheorem`)
//! in `verification/inplace_fuse_safety_kernel/` with zero code duplication.

/// Drop action when a reply token or `BridgedReply` has already been consumed (`I-FUSE-1`).
pub const DROP_ACTION_NOOP: u8 = 0;
/// Drop action when an unconsumed reply token or `BridgedReply` is dropped:
/// reply `EIO` to libfuse AND increment `kiseki_fuse_drop_without_consume_total` (`I-FUSE-2`).
pub const DROP_ACTION_REPLY_EIO_AND_COUNT: u8 = 1;

/// Bridge terminal outcome: handler completed with `Ok(val)` (`I-FUSE-3`).
pub const BRIDGE_OUTCOME_OK: u8 = 0;
/// Bridge terminal outcome: handler completed with `Err(e)` (`I-FUSE-3`).
pub const BRIDGE_OUTCOME_HANDLER_ERR: u8 = 1;
/// Bridge terminal outcome: per-request timeout fired -> reply `EIO` (`I-FUSE-3.1`).
pub const BRIDGE_OUTCOME_TIMEOUT_EIO: u8 = 2;
/// Bridge terminal outcome: async task cancelled/aborted -> reply `EINTR` (`I-FUSE-4`).
pub const BRIDGE_OUTCOME_CANCEL_EINTR: u8 = 3;

/// Session-thread exit classification: graceful unmount (`rc == 0`) (`I-FUSE-8`).
pub const SESSION_EXIT_GRACEFUL: u8 = 0;
/// Session-thread exit classification: libfuse loop returned non-zero errno (`I-FUSE-8`).
pub const SESSION_EXIT_ERRNO: u8 = 1;
/// Session-thread exit classification: Rust panic on session thread (`I-FUSE-8`).
pub const SESSION_EXIT_PANIC: u8 = 2;

/// Watchdog action: graceful exit, no failure action (`I-FUSE-8`).
pub const WATCHDOG_GRACEFUL_DONE: u8 = 0;
/// Watchdog action: surface error via `WatchdogHandle::join` (`I-FUSE-8`).
pub const WATCHDOG_PROPAGATE_ERROR: u8 = 1;
/// Watchdog action: attempt single auto-remount (`I-FUSE-8`).
pub const WATCHDOG_ATTEMPT_SINGLE_REMOUNT: u8 = 2;
/// Watchdog action: fail-fast `std::process::abort()` (`I-FUSE-8`).
pub const WATCHDOG_ABORT_PROCESS: u8 = 3;

/// `I-FUSE-1`: Consume-once reply finalization guard.
///
/// Only a `Pending` (`is_pending == true`) token may emit a libfuse reply; once
/// taken (`Pending -> Consumed`), subsequent takes return `false`.
#[must_use]
pub const fn reply_can_finalize(is_pending: bool) -> bool {
    is_pending
}

/// `I-FUSE-1`, `I-FUSE-2`: Reply-token and `BridgedReply` `Drop` decision.
///
/// Dropping a `Consumed` token (`is_pending == false`) is a no-op (`0`);
/// dropping a `Pending` token (`is_pending == true`) emits exactly one
/// `fuse_reply_err(EIO)` and increments `kiseki_fuse_drop_without_consume_total` (`1`).
#[must_use]
pub const fn reply_drop_action(is_pending: bool) -> u8 {
    if is_pending {
        DROP_ACTION_REPLY_EIO_AND_COUNT
    } else {
        DROP_ACTION_NOOP
    }
}

/// `I-FUSE-3`, `I-FUSE-3.1`, `I-FUSE-4`: Async bridge terminal outcome classifier.
///
/// Task cancellation (`task_cancelled`) takes precedence and maps to `3` (`EINTR`,
/// NOT `EIO`); deadline expiry (`timed_out`) maps to `2` (`FuseError::Timeout -> EIO`,
/// NOT `EINTR`, avoiding infinite kernel retries); otherwise `0` (`Ok`) or `1` (`Err`).
#[must_use]
pub const fn classify_bridge_outcome(
    task_cancelled: bool,
    timed_out: bool,
    handler_ok: bool,
) -> u8 {
    if task_cancelled {
        BRIDGE_OUTCOME_CANCEL_EINTR
    } else if timed_out {
        BRIDGE_OUTCOME_TIMEOUT_EIO
    } else if handler_ok {
        BRIDGE_OUTCOME_OK
    } else {
        BRIDGE_OUTCOME_HANDLER_ERR
    }
}

/// `I-FUSE-4`, `I-FUSE-7`: Every terminal bridge outcome (`0..=3`), including
/// mid-await cancellation/panic via `CancelGuard::drop`, MUST release its
/// reserved `in_flight` slot so `pending_count` never leaks.
#[must_use]
pub const fn bridge_outcome_releases_slot(outcome_code: u8) -> bool {
    outcome_code <= BRIDGE_OUTCOME_CANCEL_EINTR
}

/// `I-FUSE-4`: `ZeroOnCancel` drop-wipe predicate (`true` iff the wrapper was
/// NOT disarmed via `into_inner()`).
#[must_use]
pub const fn zero_on_cancel_should_zeroize(disarmed_into_inner: bool) -> bool {
    !disarmed_into_inner
}

/// `I-FUSE-7`: Atomic `max_pending_ops` admission gate.
///
/// Admits a new bridged FUSE request iff `current_in_flight < max_pending_ops`;
/// when `current_in_flight >= max_pending_ops`, rejects immediately with `EAGAIN`.
#[must_use]
pub const fn bridge_slot_claim_admitted(current_in_flight: u64, max_pending_ops: u64) -> bool {
    current_in_flight < max_pending_ops
}

/// `I-FUSE-7`: Idempotent, underflow-immune `pending_count` decrement on slot release.
#[must_use]
pub const fn bridge_next_pending_on_release(current_in_flight: u64, slot_was_present: bool) -> u64 {
    if slot_was_present && current_in_flight > 0 {
        current_in_flight - 1
    } else {
        current_in_flight
    }
}

/// `I-FUSE-8`: Session-thread exit classifier (`0 = Graceful`, `1 = Errno`, `2 = Panic`).
#[must_use]
pub const fn classify_session_exit(panicked: bool, loop_rc_is_zero: bool) -> u8 {
    if panicked {
        SESSION_EXIT_PANIC
    } else if loop_rc_is_zero {
        SESSION_EXIT_GRACEFUL
    } else {
        SESSION_EXIT_ERRNO
    }
}

/// `I-FUSE-8`: Session-thread crash watchdog & single-retry `auto_remount` automaton.
///
/// - Graceful exit (`exit_class == 0`) -> `0 = GracefulDone`.
/// - Crash under `PropagateError` -> `1 = PropagateError`.
/// - Crash under `Abort` with `auto_remount && !remount_already_attempted` -> `2 = AttemptSingleRemount`.
/// - Second crash (`remount_already_attempted`) or `!auto_remount` -> `3 = AbortProcess`.
#[must_use]
pub const fn watchdog_crash_action(
    exit_class: u8,
    propagate_error_mode: bool,
    auto_remount_enabled: bool,
    remount_already_attempted: bool,
) -> u8 {
    if exit_class == SESSION_EXIT_GRACEFUL {
        WATCHDOG_GRACEFUL_DONE
    } else if propagate_error_mode {
        WATCHDOG_PROPAGATE_ERROR
    } else if auto_remount_enabled && !remount_already_attempted {
        WATCHDOG_ATTEMPT_SINGLE_REMOUNT
    } else {
        WATCHDOG_ABORT_PROCESS
    }
}
