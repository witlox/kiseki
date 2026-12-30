//! Async bridge — moves [`Reply*`](crate::reply) tokens across the
//! libfuse-session-thread / tokio-task boundary (I-FUSE-3 + I-FUSE-7).
//!
//! Reply tokens hold a raw `*mut sys::fuse_req` and are `!Send` by
//! construction (raw pointers don't auto-impl `Send`). The bridge is
//! the *only* way for a handler to finalize a reply on a tokio task,
//! and it does so via a typed [`BridgedReply`] envelope that wraps
//! the raw pointer with `unsafe impl Send` — narrow, audited, single-
//! purpose.
//!
//! # Bridge lifecycle for one request
//!
//! 1. The trampoline allocates a [`RequestId`]
//!    and registers a slot in the in-flight `DashMap`. If the cap
//!    `max_pending_ops` is hit, the trampoline replies `EIO`
//!    immediately and returns (I-FUSE-7).
//! 2. The trampoline calls into the user's [`Filesystem`](crate::filesystem::Filesystem)
//!    impl synchronously. The handler either:
//!    - consumes the reply token directly (sync path: reply finalizes
//!      on the libfuse session thread, no bridge involvement), or
//!    - calls [`Bridge::spawn`] which takes the reply token + a future
//!      and finalizes via the bridge after the future completes.
//! 3. If `Bridge::spawn` is used, the future runs on the configured
//!    tokio runtime under a [`tokio::time::timeout`] (I-FUSE-3.1
//!    default 30 s). If the program that waits is being killed or the
//!    session ends, the future is dropped and the wrapper
//!    sends `EINTR` (I-FUSE-4); timeout sends [`FuseError::Timeout`].
//! 4. On any terminal state (success / error / cancel / timeout) the
//!    in-flight slot is removed, freeing capacity for new ops.
//!
//! # Cap accounting (I-FUSE-7)
//!
//! `max_pending_ops` is enforced via an `AtomicU64` counter alongside
//! the `DashMap`. The trampoline checks-and-increments atomically; if
//! the post-increment value exceeds the cap, the trampoline rolls back
//! the increment and replies `EIO` to libfuse. (Using the DashMap's
//! own `len()` for the check would race against concurrent inserts.)

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use kiseki_fuse_sys as sys;
use tokio::runtime::Handle;
use tokio::sync::{watch, Notify};

use crate::error::FuseError;
use crate::reply::ReplyToken;
use crate::request::{Request, RequestId};

/// `Send` envelope around a libfuse `*mut fuse_req` and the op name.
///
/// Used internally by [`Bridge`] to move a finalize-target across the
/// session-thread / tokio-task boundary without losing the I-FUSE-1
/// drop-without-consume protection. The envelope's `Drop` runs the
/// same EIO-and-counter logic as the reply tokens themselves.
///
/// # Safety
///
/// The wrapping `unsafe impl Send` is sound because libfuse documents
/// `fuse_reply_*` as thread-safe with respect to a single `fuse_req_t`
/// (each request handle is finalized exactly once, from any thread).
/// We hold the only Rust reference to the pointer between
/// `BridgedReply::new` and `BridgedReply::into_raw` (both private).
pub struct BridgedReply {
    /// `None` means the original reply was already in the consumed
    /// state when handed to the bridge — no-op finalize.
    raw: Option<RawBridged>,
}

struct RawBridged {
    req: *mut sys::fuse_req,
    op: &'static str,
}

// SAFETY: libfuse documents `fuse_reply_*` as thread-safe for a given
// request handle (one finalize per request, callable from any thread).
// The bridge holds the unique Rust reference to `req` between
// `BridgedReply::new` and `into_raw`, so concurrent finalize is
// impossible.
unsafe impl Send for RawBridged {}

impl BridgedReply {
    /// Build a bridged envelope from a raw libfuse request handle.
    ///
    /// # Safety
    ///
    /// Caller is the [`reply::ReplyToken::into_bridged`](crate::reply::ReplyToken::into_bridged)
    /// implementation. `req` must be the still-pending request the
    /// reply token wrapped, and must not be finalized via any other
    /// path until [`BridgedReply::into_raw`] is called by the bridge.
    pub(crate) unsafe fn new(req: *mut sys::fuse_req, op: &'static str) -> Self {
        Self {
            raw: Some(RawBridged { req, op }),
        }
    }

    /// Build a no-op envelope. Used when the reply token was already
    /// consumed before reaching the bridge.
    pub(crate) const fn dummy(_op: &'static str) -> Self {
        Self { raw: None }
    }

    /// Pull out the raw pointer + op name for finalization.
    ///
    /// `None` means the envelope was a dummy (already-consumed token);
    /// the caller should skip finalization.
    pub(crate) fn into_raw(mut self) -> Option<(*mut sys::fuse_req, &'static str)> {
        let parts = self.raw.take()?;
        // bypass our Drop — we'll finalize manually.
        std::mem::forget(self);
        Some((parts.req, parts.op))
    }
}

impl Drop for BridgedReply {
    fn drop(&mut self) {
        let taken = self.raw.take();
        if crate::fuse_safety_kernel::reply_drop_action(taken.is_some())
            == crate::fuse_safety_kernel::DROP_ACTION_REPLY_EIO_AND_COUNT
        {
            if let Some(parts) = taken {
                // Bridged envelope dropped without finalize — same I-FUSE-2
                // shape as a Reply* token, redirected through the same
                // counter.
                // SAFETY: see RawBridged unsafe impl Send.
                unsafe {
                    sys::fuse_reply_err(parts.req, libc::EIO);
                }
                crate::reply::record_drop_without_consume(parts.op);
                tracing::warn!(
                    op = parts.op,
                    "kiseki-fuse: BridgedReply dropped without finalize; replied EIO"
                );
                #[cfg(debug_assertions)]
                panic!(
                    "kiseki-fuse: BridgedReply for op={} dropped without finalize",
                    parts.op
                );
            }
        }
    }
}

/// Configuration the bridge needs from [`KisekiFuseConfig`](crate::mount::KisekiFuseConfig).
#[derive(Debug, Clone, Copy)]
pub(crate) struct BridgeConfig {
    pub handler_timeout: Duration,
    pub max_pending_ops: u64,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            handler_timeout: Duration::from_secs(30),
            max_pending_ops: 1024,
        }
    }
}

/// In-flight request handle stored in the bridge's DashMap.
///
/// Keeping the slot occupies bridge capacity; it is removed when the
/// finalize task completes.
#[derive(Default)]
struct BridgeSlot {
    /// The kernel said that a signal came for the program that waits.
    signalled: Arc<Notify>,
}

/// The async bridge.
///
/// One bridge per mount; created by [`mount`](crate::mount::mount) and
/// passed into the [`Filesystem`](crate::filesystem::Filesystem) impl
/// via [`OpContext`](crate::filesystem::OpContext) on every op.
#[derive(Clone)]
pub struct Bridge {
    inner: Arc<BridgeInner>,
}

struct BridgeInner {
    in_flight: DashMap<RequestId, BridgeSlot>,
    pending_count: AtomicU64,
    runtime: Handle,
    config: BridgeConfig,
    /// The session is over.
    ending: watch::Sender<bool>,
}

impl Bridge {
    /// Build a bridge from a tokio runtime handle + config.
    pub(crate) fn new(runtime: Handle, config: BridgeConfig) -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                in_flight: DashMap::new(),
                pending_count: AtomicU64::new(0),
                runtime,
                config,
                ending: watch::Sender::new(false),
            }),
        }
    }

    /// Try to claim a slot for a new in-flight request. `Ok` means
    /// the slot is reserved (caller must call
    /// [`Bridge::release_slot`] when the request finalizes); `Err`
    /// means the cap is hit (caller should reply with it).
    ///
    /// I-FUSE-7. The check-and-increment is atomic via
    /// `compare_exchange_weak`-loop so concurrent trampolines cannot
    /// overshoot the cap.
    pub(crate) fn try_claim_slot(&self, id: RequestId) -> Result<(), FuseError> {
        let cap = self.inner.config.max_pending_ops;
        let mut current = self.inner.pending_count.load(Ordering::Acquire);
        loop {
            if !crate::fuse_safety_kernel::bridge_slot_claim_admitted(current, cap) {
                return Err(FuseError::Io);
            }
            match self.inner.pending_count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.inner.in_flight.insert(id, BridgeSlot::default());
        Ok(())
    }

    /// Release a previously-claimed slot. Idempotent.
    pub(crate) fn release_slot(&self, id: RequestId) {
        let was_present = self.inner.in_flight.remove(&id).is_some();
        if was_present {
            let mut current = self.inner.pending_count.load(Ordering::Acquire);
            while let Err(actual) = self.inner.pending_count.compare_exchange_weak(
                current,
                crate::fuse_safety_kernel::bridge_next_pending_on_release(current, true),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                current = actual;
            }
        }
    }

    /// End every request early and wait until each has its answer: libfuse
    /// frees what they answer to with the session. No new one comes any more.
    #[doc(hidden)]
    pub fn finish(&self) {
        self.inner.ending.send_replace(true);
        while self.in_flight() > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Current in-flight count — exposed for tests + observability.
    #[must_use]
    pub fn in_flight(&self) -> u64 {
        self.inner.pending_count.load(Ordering::Acquire)
    }

    /// Configured cap.
    #[must_use]
    pub fn max_pending_ops(&self) -> u64 {
        self.inner.config.max_pending_ops
    }

    // ----- test-only helpers (`#[doc(hidden)]`; not part of stable API) -----

    /// Test-only: build a bridge with an explicit cap + timeout.
    #[doc(hidden)]
    #[must_use]
    pub fn for_test(runtime: Handle, handler_timeout: Duration, max_pending_ops: u64) -> Self {
        Self::new(
            runtime,
            BridgeConfig {
                handler_timeout,
                max_pending_ops,
            },
        )
    }

    /// Test-only: claim a slot directly, bypassing `spawn`. Used by
    /// `tests/safety_contract.rs` to exercise I-FUSE-7 in isolation.
    #[doc(hidden)]
    pub fn try_claim_slot_for_test(&self, id: RequestId) -> Result<(), FuseError> {
        self.try_claim_slot(id)
    }

    /// Test-only: release a slot directly.
    #[doc(hidden)]
    pub fn release_slot_for_test(&self, id: RequestId) {
        self.release_slot(id);
    }

    /// Spawn an async handler. Takes ownership of a reply token,
    /// converts it to a `Send` envelope, and runs the future on the
    /// configured tokio runtime under a per-request timeout. Sends
    /// the appropriate finalize call to libfuse on completion.
    ///
    /// # Cancellation
    ///
    /// If the program that asked is being killed, the session ends, or the
    /// spawned task is cancelled in another way, the bridge replies `EINTR`
    /// to libfuse — I-FUSE-4. The user's plaintext buffers should be
    /// wrapped in [`ZeroOnCancel`](crate::zeroize::ZeroOnCancel) so
    /// cancellation also zeroes any captured bytes.
    ///
    /// # Timeout
    ///
    /// If the future does not complete within
    /// [`KisekiFuseConfig::handler_timeout`](crate::mount::KisekiFuseConfig)
    /// (default 30 s), the bridge replies [`FuseError::Timeout`] →
    /// `EIO` — I-FUSE-3.1.
    pub fn spawn<R, F>(&self, request: &Request, reply: R, fut: F)
    where
        R: ReplyToken + 'static,
        F: std::future::Future<Output = Result<R::Output, FuseError>> + Send + 'static,
    {
        let (request_id, caller) = (request.id, request.caller_pid);
        // I-FUSE-7: enforce max_pending_ops by claim-or-refuse. If
        // the cap is hit, finalize the reply with EIO inline and
        // return — never schedule the future.
        if let Err(refused) = self.try_claim_slot(request_id) {
            tracing::warn!("kiseki-fuse: too many requests under way; one is refused (I-FUSE-7)");
            let bridged = reply.into_bridged();
            if let Some((req, _op)) = bridged.into_raw() {
                // SAFETY: bridged owns `req` and we are about to
                // finalize it exactly once. Not EAGAIN: that tells a program that
                // the file is non-blocking, and some take it for the end.
                unsafe {
                    sys::fuse_reply_err(req, refused.to_errno());
                }
            }
            return;
        }
        let bridged = reply.into_bridged();
        let timeout = self.inner.config.handler_timeout;
        let bridge = self.clone();
        if let Some(raw) = &bridged.raw {
            // SAFETY: the request is not answered yet, so it is there. What the
            // callback gets is a number, not memory that could be gone: it can
            // run while the answer is given.
            unsafe {
                let id = request_id.0 as usize as *mut ::core::ffi::c_void;
                sys::fuse_req_interrupt_func(raw.req, Some(interrupted), id);
            }
        }
        // Made here: a task that is dropped before it ran answers, too.
        let guard = CancelGuard::new(bridged, self.clone(), request_id);
        let slot = self.inner.in_flight.get(&request_id);
        let signalled = slot.map_or_else(Arc::default, |slot| Arc::clone(&slot.signalled));
        let mut ending = self.inner.ending.subscribe();
        self.inner.runtime.spawn(async move {
            // Run the user's future under a timeout. tokio's timeout
            // returns Err(_) on the deadline; we fall through to
            // FuseError::Timeout. If the future panics or the task is
            // cancelled before that, the guard's Drop finalizes with EINTR.
            // `None`: nobody waits for the answer any more.
            let raw_res = tokio::select! {
                biased;
                done = tokio::time::timeout(timeout, fut) => Some(done),
                () = killed(caller, &signalled) => None,
                _ = ending.wait_for(|over| *over) => None,
            };
            let ended = raw_res.map(|in_time| in_time.map_err(|_| Late));
            let (outcome_code, result) = outcome_of(ended);
            // Disarm the guard and route through finalize.
            let bridged = guard.disarm();
            R::finalize_bridged(bridged, result);
            if crate::fuse_safety_kernel::bridge_outcome_releases_slot(outcome_code) {
                bridge.release_slot(request_id);
            }
        });
    }
}

/// The time that a request may take was over.
struct Late;

/// What a request gets that ended like this, and the code of that. `None` is
/// one that was given up.
fn outcome_of<T>(ended: Option<Result<Result<T, FuseError>, Late>>) -> (u8, Result<T, FuseError>) {
    use crate::fuse_safety_kernel::{classify_bridge_outcome, BRIDGE_OUTCOME_CANCEL_EINTR};
    let code = classify_bridge_outcome(
        ended.is_none(),
        matches!(ended, Some(Err(Late))),
        matches!(ended, Some(Ok(Ok(_)))),
    );
    let result = match (code, ended) {
        (BRIDGE_OUTCOME_CANCEL_EINTR, _) => Err(FuseError::Errno(libc::EINTR)),
        (_, Some(Ok(answer))) => answer,
        _ => Err(FuseError::Timeout),
    };
    (code, result)
}

/// Until the thread `caller`, which waits for the answer, is being killed.
///
/// The kernel tells of the first signal only, whatever it is. A program that
/// has a handler for it, such as for a profiler's timer, does not expect that a
/// read of a file fails for that.
async fn killed(caller: u32, signalled: &Notify) {
    signalled.notified().await;
    let mut pause = Duration::from_millis(50);
    while !is_being_killed(caller) {
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(1));
    }
}

/// Whether a signal that ends the program waits for `thread` to come back from
/// the kernel. `false` where that cannot be seen.
fn is_being_killed(thread: u32) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{thread}/status"));
    status.is_ok_and(|status| has_deadly_signal(&status))
}

fn has_deadly_signal(status: &str) -> bool {
    /// What a program survives that does nothing about it.
    const HARMLESS: [i32; 8] = [
        libc::SIGCHLD,
        libc::SIGCONT,
        libc::SIGSTOP,
        libc::SIGTSTP,
        libc::SIGTTIN,
        libc::SIGTTOU,
        libc::SIGURG,
        libc::SIGWINCH,
    ];
    let set = |name: &str| {
        let mask = status.lines().find_map(|line| line.strip_prefix(name));
        mask.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
    };
    let sets = || {
        Some((
            set("SigPnd:")? | set("ShdPnd:")?,
            set("SigBlk:")? | set("SigIgn:")? | set("SigCgt:")?,
        ))
    };
    let Some((pending, dealt_with)) = sets() else {
        return false;
    };
    let harmless = HARMLESS
        .iter()
        .fold(0, |all, signal| all | 1_u64 << (signal - 1));
    pending & !dealt_with & !harmless != 0
}

/// The kernel says that a signal came for the program which waits for `req`.
/// libfuse calls it with the request locked, so nothing is answered here.
unsafe extern "C" fn interrupted(req: sys::fuse_req_t, id: *mut ::core::ffi::c_void) {
    // SAFETY: libfuse keeps `req` during the call. Its userdata is the
    // `MountState` that `Session::create` set, which is there until the loop
    // that calls this has ended.
    let state = unsafe { &*sys::fuse_req_userdata(req).cast::<crate::session::MountState>() };
    let id = RequestId(id as usize as u64);
    if let Some(slot) = state.bridge.inner.in_flight.get(&id) {
        slot.signalled.notify_one();
    }
}

/// Drop-guard around a [`BridgedReply`] that converts task
/// cancellation into a FUSE `EINTR` finalize (I-FUSE-4) and releases
/// the reserved in-flight slot (I-FUSE-7).
///
/// While the task is running, the guard owns the bridged reply. On
/// successful completion the handler calls [`CancelGuard::disarm`],
/// which extracts the bridged reply and lets the regular finalize
/// path consume it. If `disarm` is *not* called (the future was
/// cancelled mid-await, or panicked), the guard's `Drop` runs,
/// finalizes with `EINTR`, and releases the bridge slot.
struct CancelGuard {
    bridged: Option<BridgedReply>,
    bridge: Bridge,
    request_id: RequestId,
}

impl CancelGuard {
    fn new(bridged: BridgedReply, bridge: Bridge, request_id: RequestId) -> Self {
        Self {
            bridged: Some(bridged),
            bridge,
            request_id,
        }
    }

    fn disarm(mut self) -> BridgedReply {
        self.bridged
            .take()
            .expect("kiseki-fuse: CancelGuard::disarm called twice (BUG)")
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(bridged) = self.bridged.take() {
            let outcome_code =
                crate::fuse_safety_kernel::classify_bridge_outcome(true, false, false);
            debug_assert_eq!(
                outcome_code,
                crate::fuse_safety_kernel::BRIDGE_OUTCOME_CANCEL_EINTR
            );
            // Future was cancelled — finalize EINTR.
            if let Some((req, _op)) = bridged.into_raw() {
                // SAFETY: `req` is the bridge's owned request handle;
                // see RawBridged::Send. Single-finalize is preserved
                // because BridgedReply::into_raw consumes the option.
                unsafe {
                    sys::fuse_reply_err(req, libc::EINTR);
                }
            }
            if crate::fuse_safety_kernel::bridge_outcome_releases_slot(outcome_code) {
                self.bridge.release_slot(self.request_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_handle() -> Handle {
        // tokio::runtime::Handle requires a live runtime. Build one
        // we own and leak — the bridge just needs `spawn` to work.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("kiseki-fuse: build tokio runtime in test");
        let h = rt.handle().clone();
        // Leak the runtime so it stays alive for the test process.
        std::mem::forget(rt);
        h
    }

    #[test]
    fn slot_cap_blocks_at_limit() {
        let bridge = Bridge::new(
            fake_handle(),
            BridgeConfig {
                handler_timeout: Duration::from_millis(100),
                max_pending_ops: 2,
            },
        );
        assert!(bridge.try_claim_slot(RequestId(1)).is_ok());
        assert!(bridge.try_claim_slot(RequestId(2)).is_ok());
        // Cap hit.
        assert!(matches!(
            bridge.try_claim_slot(RequestId(3)),
            Err(FuseError::Io)
        ));
        // Releasing makes capacity again.
        bridge.release_slot(RequestId(1));
        assert!(bridge.try_claim_slot(RequestId(3)).is_ok());
    }

    #[test]
    fn a_program_is_killed_by_what_it_does_nothing_about() {
        let status = |pending: u64, shared: u64, caught: u64| {
            format!(
                "Name:\tcat\nSigPnd:\t{pending:016x}\nShdPnd:\t{shared:016x}\n\
                 SigBlk:\t{:016x}\nSigIgn:\t{:016x}\nSigCgt:\t{caught:016x}\n",
                0, 0
            )
        };
        let bit = |signal: i32| 1_u64 << (signal - 1);
        let (kill, quit) = (bit(libc::SIGKILL), bit(libc::SIGQUIT));
        assert!(has_deadly_signal(&status(kill, 0, 0)));
        assert!(has_deadly_signal(&status(0, quit, 0)));
        assert!(!has_deadly_signal(&status(0, quit, quit)), "caught");
        assert!(!has_deadly_signal(&status(0, bit(libc::SIGTSTP), 0)));
        assert!(!has_deadly_signal(&status(0, 0, 0)));
        assert!(!has_deadly_signal("no such lines"));
    }

    /// I-FUSE-3.1, I-FUSE-4.
    #[test]
    fn how_a_request_ended_says_what_it_gets() {
        let errno = |ended| outcome_of::<u8>(ended).1.map_err(|e| e.to_errno());
        assert_eq!(errno(Some(Ok(Ok(7)))), Ok(7));
        assert_eq!(errno(Some(Ok(Err(FuseError::NotFound)))), Err(libc::ENOENT));
        assert_eq!(errno(Some(Err(Late))), Err(libc::EIO));
        assert_eq!(errno(None), Err(libc::EINTR));
    }

    #[test]
    fn release_is_idempotent() {
        let bridge = Bridge::new(
            fake_handle(),
            BridgeConfig {
                handler_timeout: Duration::from_millis(100),
                max_pending_ops: 4,
            },
        );
        bridge.try_claim_slot(RequestId(7)).expect("claim succeeds");
        bridge.release_slot(RequestId(7));
        bridge.release_slot(RequestId(7));
        assert_eq!(bridge.in_flight(), 0);
    }
}
