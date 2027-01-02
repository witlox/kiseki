//! I-A7: the keyserver's key-lifecycle records (`theorem.md` §4 (A),
//! route (a)).
//!
//! The keyserver is not a member of the storage cluster's audit group, so
//! it commits each record there through
//! `StorageAdminService.ForwardAuditEvent` (ADR-025, 2026-12-22
//! amendment). [`audited`] commits `requested` **before** the key
//! operation and refuses the operation if that record cannot commit; the
//! outcome is recorded after. A tenant's objection to a shred is the one
//! exception ([`recorded_after`]).

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use kiseki_audit::origin::OriginSequence;
use kiseki_audit::{audit_text, AuditText, Reported};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;
use kiseki_transport::roles::ROLE_FABRIC;
use tonic::{Code, Status};
use tracing::Instrument;

use crate::keyserver_client::{mtls_channel, KeyserverClientConfig, CALL_LIMIT};

/// The longest description the audit leader accepts, in bytes
/// (`audit_forward::MAX_DESCRIPTION_BYTES`).
const MAX_DESCRIPTION_BYTES: usize = 4096;
/// The longest actor it accepts (`audit_forward::MAX_ACTOR_BYTES`).
const MAX_ACTOR_BYTES: usize = 256;

/// Which key-lifecycle class a record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEventKind {
    /// A new epoch of the system key, or of the key of a tenant.
    Rotation,
    /// A crypto-shred, or a break-glass step towards one.
    Destruction,
    /// A step towards a key of a tenant's own, at its external provider (ADR-028).
    Provider,
    /// Somebody may get at the keys in this keyserver's memory (I-O7).
    Exposed,
}

/// One record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRecord {
    /// Its class.
    pub kind: KeyEventKind,
    /// The tenant whose trail it belongs to; `None` for the system's.
    pub tenant: Option<OrgId>,
    /// Who asked.
    pub actor: AuditText,
    /// What, with the phase first so a clipped record still shows it.
    pub description: AuditText,
    /// When, by this keyserver's clock ([`now_ms`]). It may be recorded much later.
    pub at_ms: u64,
}

/// Where key-lifecycle records are committed.
#[tonic::async_trait]
pub trait KeyAudit: Send + Sync {
    /// Commit `record`; `Ok` only once it is durable.
    ///
    /// # Errors
    /// Why it did not commit, as far as is known.
    async fn commit(&self, record: &KeyRecord) -> Result<(), String>;
}

/// The callers with a key operation in progress. An operation outlives a
/// caller that goes away and records commit one at a time, so without a
/// bound one caller could queue enough of them to starve every other's.
#[derive(Clone, Default)]
pub struct InFlight(Arc<Mutex<HashSet<String>>>);

/// One caller's place in [`InFlight`], given up on drop.
pub struct Slot {
    held: InFlight,
    caller: String,
}

impl InFlight {
    /// Take `caller`'s one place.
    ///
    /// # Errors
    /// `RESOURCE_EXHAUSTED` while an earlier operation of the same caller
    /// is still in progress.
    pub fn enter(&self, caller: String) -> Result<Slot, Status> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !held.insert(caller.clone()) {
            return Err(Status::resource_exhausted(
                "an earlier key operation by this caller is still in progress",
            ));
        }
        drop(held);
        Ok(Slot {
            held: self.clone(),
            caller,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.held
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.caller);
    }
}

/// A key operation about to be recorded and run.
pub struct KeyAction {
    /// Its class.
    pub kind: KeyEventKind,
    /// The tenant whose keys it touches; `None` for the system key.
    pub tenant: Option<OrgId>,
    /// Who asked.
    pub actor: AuditText,
    /// The operation and its arguments.
    pub what: AuditText,
    /// The caller's place, held until the outcome is recorded.
    pub slot: Option<Slot>,
}

impl KeyAction {
    fn record(&self, phase: &AuditText) -> KeyRecord {
        KeyRecord {
            kind: self.kind,
            tenant: self.tenant,
            actor: clip(self.actor.clone(), MAX_ACTOR_BYTES),
            description: clip(audit_text![phase, ": ", self.what], MAX_DESCRIPTION_BYTES),
            at_ms: now_ms(),
        }
    }
}

/// `s`, cut on a character boundary and marked if longer than `max` bytes:
/// the audit leader refuses a longer field, and the operation with it.
fn clip(s: AuditText, max: usize) -> AuditText {
    const MARK: &str = " [clipped]";
    if s.len() > max {
        audit_text![s.cut(max - MARK.len()), MARK]
    } else {
        s
    }
}

/// How long a key operation may take once its request is recorded. The key
/// group's write waits for a quorum with no limit of its own.
const EFFECT_LIMIT: Duration = Duration::from_secs(10);

/// Run `effect` between its two records. `applied` words a success.
///
/// All three steps run in a task of their own: a caller that disconnects
/// or times out does not take the outcome record with it. `effect` is
/// called only after `requested` commits, so a time it reads is the
/// operation's own.
///
/// # Errors
/// `UNAVAILABLE`, with `effect` never called, if `requested` does not
/// commit; otherwise `effect`'s own error, or `DEADLINE_EXCEEDED` if it
/// did not finish in time and may still take effect. An outcome that
/// cannot be recorded is logged: the trail then shows the request with no
/// outcome.
pub async fn audited<T, Fut>(
    audit: Arc<dyn KeyAudit>,
    action: KeyAction,
    effect: impl FnOnce() -> Fut + Send + 'static,
    applied: impl FnOnce(&T) -> AuditText + Send + 'static,
) -> Result<T, Status>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, Status>> + Send + 'static,
{
    detached(async move {
        audit
            .commit(&action.record(&"requested".into()))
            .await
            .map_err(|e| {
                Status::unavailable(format!("audit log: {e}; the operation was not attempted"))
            })?;
        run_and_record(audit.as_ref(), &action, effect, applied).await
    })
    .await
}

/// Run `effect` first and record only its outcome. For a step that can
/// only prevent a key's destruction (a tenant's objection to a break-glass
/// shred): refusing it because the audit log is down would let the
/// irreversible shred run.
///
/// # Errors
/// As [`audited`], except that nothing is refused for want of a record.
pub async fn recorded_after<T, Fut>(
    audit: Arc<dyn KeyAudit>,
    action: KeyAction,
    effect: impl FnOnce() -> Fut + Send + 'static,
    applied: impl FnOnce(&T) -> AuditText + Send + 'static,
) -> Result<T, Status>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, Status>> + Send + 'static,
{
    detached(async move { run_and_record(audit.as_ref(), &action, effect, applied).await }).await
}

async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, Status>> + Send + 'static,
) -> Result<T, Status> {
    tokio::spawn(work.in_current_span())
        .await
        .unwrap_or_else(|e| Err(Status::internal(format!("outcome unconfirmed: {e}"))))
}

async fn run_and_record<T, Fut>(
    audit: &dyn KeyAudit,
    action: &KeyAction,
    effect: impl FnOnce() -> Fut,
    applied: impl FnOnce(&T) -> AuditText,
) -> Result<T, Status>
where
    Fut: Future<Output = Result<T, Status>>,
{
    let result = tokio::time::timeout(EFFECT_LIMIT, effect())
        .await
        .unwrap_or_else(|_| {
            Err(Status::deadline_exceeded(format!(
                "no answer in {EFFECT_LIMIT:?}; it may still take effect"
            )))
        });
    let phase = match &result {
        Ok(v) => applied(v),
        // The state machine answered no.
        Err(s) if matches!(s.code(), Code::FailedPrecondition | Code::AlreadyExists) => {
            audit_text!["refused (", Reported(s.message()), ")"]
        }
        // A write whose answer was lost may still have committed.
        Err(s) => audit_text!["failed, outcome unconfirmed (", Reported(s.message()), ")"],
    };
    if let Err(e) = audit.commit(&action.record(&phase)).await {
        tracing::error!(
            target: "kiseki_audit",
            error = %e,
            what = %action.what,
            tenant = action.tenant.map(|t| t.0.to_string()).unwrap_or_default(),
            actor = %action.actor,
            %phase,
            "outcome record failed; the audit log does not show how this operation ended"
        );
    }
    result
}

/// Commits to the storage cluster's audit group over mTLS, trying each
/// address in turn: only the group's leader accepts a record.
pub struct ForwardedKeyAudit {
    cfg: KeyserverClientConfig,
    sequence: OriginSequence,
    /// The address that last committed. Held for a whole commit: records go
    /// one at a time, so no key is retried from outside the leader's
    /// dedupe window.
    turn: tokio::sync::Mutex<usize>,
    deadline: Duration,
}

impl ForwardedKeyAudit {
    /// How long one record may take, all retries included.
    pub const DEADLINE: Duration = Duration::from_secs(15);
    const ATTEMPT: Duration = Duration::from_secs(5);
    const BACKOFF: Duration = Duration::from_millis(50);

    /// Commit through `cfg.addrs`, the storage nodes' management addresses,
    /// presenting `cfg`'s certificate, which must carry the keyserver role.
    #[must_use]
    pub fn new(cfg: KeyserverClientConfig) -> Self {
        Self {
            cfg,
            sequence: OriginSequence::new(),
            turn: tokio::sync::Mutex::new(0),
            deadline: Self::DEADLINE,
        }
    }

    /// Give up on a record after `deadline` instead.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    async fn send(&self, addr: &str, req: pb::ForwardAuditEventRequest) -> Result<(), Status> {
        let ch = mtls_channel(&self.cfg, addr, ROLE_FABRIC, CALL_LIMIT)
            .await
            .map_err(Status::unavailable)?;
        // `applied: false` is a retry of a record already committed.
        pb::storage_admin_service_client::StorageAdminServiceClient::new(ch)
            .forward_audit_event(req)
            .await
            .map(|_| ())
    }

    async fn attempts(&self, record: &KeyRecord, last: &mut String) -> Result<(), String> {
        let n = self.cfg.addrs.len();
        if n == 0 {
            return Err("no audit address configured".into());
        }
        let mut turn = self.turn.lock().await;
        // One key for the record, the same on every attempt.
        let origin_seq = self
            .sequence
            .next()
            .ok_or("this boot's audit sequence is exhausted")?;
        let request = pb::ForwardAuditEventRequest {
            origin_seq,
            origin_incarnation: self.sequence.incarnation(),
            event_type: match record.kind {
                KeyEventKind::Rotation => pb::ForwardedAuditEventType::KeyRotation,
                KeyEventKind::Destruction => pb::ForwardedAuditEventType::KeyDestruction,
                KeyEventKind::Provider => pb::ForwardedAuditEventType::PolicyChange,
                KeyEventKind::Exposed => pb::ForwardedAuditEventType::SecurityDowngradeEnabled,
            }
            .into(),
            tenant_id: record
                .tenant
                .map(|t| t.0.as_bytes().to_vec())
                .unwrap_or_default(),
            actor: record.actor.as_str().to_owned(),
            description: record.description.as_str().to_owned(),
            timestamp: Some(at(record.at_ms)),
            declared_origin: String::new(),
        };
        loop {
            let mut refused = 0;
            for _ in 0..n {
                let addr = &self.cfg.addrs[*turn % n];
                match tokio::time::timeout(Self::ATTEMPT, self.send(addr, request.clone())).await {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(s)) => {
                        *last = format!("{addr}: {}", s.message());
                        match s.code() {
                            // About this record: no other node differs.
                            Code::InvalidArgument => return Err(last.clone()),
                            // A misconfiguration if every address says so:
                            // not admitted, or not the management port.
                            Code::PermissionDenied | Code::Unimplemented => refused += 1,
                            _ => {}
                        }
                    }
                    Err(_) => *last = format!("{addr}: no answer in {:?}", Self::ATTEMPT),
                }
                *turn = (*turn + 1) % n;
            }
            if refused == n {
                return Err(format!("every audit address refused; {last}"));
            }
            tokio::time::sleep(Self::BACKOFF).await;
        }
    }
}

#[tonic::async_trait]
impl KeyAudit for ForwardedKeyAudit {
    async fn commit(&self, record: &KeyRecord) -> Result<(), String> {
        let mut last = String::from("no audit address answered");
        match tokio::time::timeout(self.deadline, self.attempts(record, &mut last)).await {
            Ok(r) => r,
            Err(_) => Err(format!("not committed within {:?}: {last}", self.deadline)),
        }
    }
}

/// This keyserver's clock.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// It does not measure its own synchronisation, so the quality is `Unsync`; the audit log's
/// sequence is what orders records.
fn at(ms: u64) -> pb::DeltaTimestamp {
    pb::DeltaTimestamp {
        hlc: Some(pb::HybridLogicalClock {
            physical_ms: ms,
            logical: 0,
            node_id: 0,
        }),
        wall: Some(pb::WallTime {
            millis_since_epoch: ms,
            timezone: "UTC".into(),
        }),
        quality: pb::ClockQuality::Unsync.into(),
    }
}

/// Test and dev profiles only: records go to the process log, and nothing
/// makes them durable. Production refuses to start without an audit address.
pub struct LogOnlyKeyAudit;

#[tonic::async_trait]
impl KeyAudit for LogOnlyKeyAudit {
    async fn commit(&self, r: &KeyRecord) -> Result<(), String> {
        tracing::warn!(
            target: "kiseki_audit",
            kind = ?r.kind,
            tenant = r.tenant.map(|t| t.0.to_string()).unwrap_or_default(),
            actor = %r.actor,
            description = %r.description,
            "key-lifecycle record (process log only)"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_audit::Named;

    /// Records each phase in order, failing from the `fail_from`th on.
    struct Trail {
        seen: Mutex<Vec<String>>,
        fail_from: usize,
    }

    #[tonic::async_trait]
    impl KeyAudit for Trail {
        async fn commit(&self, r: &KeyRecord) -> Result<(), String> {
            let mut seen = self.seen.lock().unwrap();
            if seen.len() >= self.fail_from {
                return Err("no quorum".into());
            }
            seen.push(r.description.to_string());
            Ok(())
        }
    }

    fn trail(fail_from: usize) -> Arc<Trail> {
        Arc::new(Trail {
            seen: Mutex::new(Vec::new()),
            fail_from,
        })
    }

    fn action(what: &'static str) -> KeyAction {
        KeyAction {
            kind: KeyEventKind::Destruction,
            tenant: Some(OrgId(uuid::Uuid::from_u128(7))),
            actor: "CN=alice".into(),
            what: what.into(),
            slot: None,
        }
    }

    #[tokio::test]
    async fn the_request_is_recorded_before_the_effect_and_the_outcome_after() {
        let t = trail(usize::MAX);
        let seen = t.clone();
        let effect = move || async move {
            seen.seen.lock().unwrap().push("EFFECT".into());
            Ok::<_, Status>(3)
        };
        let r = audited(t.clone(), action("shred"), effect, |n| {
            audit_text!["applied (", *n, ")"]
        })
        .await;
        assert_eq!(r.unwrap(), 3);
        assert_eq!(
            *t.seen.lock().unwrap(),
            ["requested: shred", "EFFECT", "applied (3): shred"]
        );
    }

    #[tokio::test]
    async fn an_operation_whose_request_cannot_be_recorded_does_not_run() {
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        let effect = move || async move {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok::<_, Status>(())
        };
        let err = audited(trail(0), action("shred"), effect, |()| "applied".into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::Unavailable);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failure_is_recorded_and_a_lost_outcome_does_not_hide_the_result() {
        for (status, phase) in [
            (
                Status::unavailable("quorum lost"),
                "failed, outcome unconfirmed (quorum lost): shred",
            ),
            // A definite refusal is not recorded as a doubtful one.
            (
                Status::failed_precondition("the tenant admin objected"),
                "refused (the tenant admin objected): shred",
            ),
        ] {
            let t = trail(usize::MAX);
            let fails = move || async move { Err::<(), _>(status) };
            audited(t.clone(), action("shred"), fails, |()| "applied".into())
                .await
                .unwrap_err();
            assert_eq!(t.seen.lock().unwrap()[1], phase);
        }
        let r = audited(
            trail(1),
            action("shred"),
            || async { Ok::<_, Status>(()) },
            |()| "applied".into(),
        )
        .await;
        assert!(r.is_ok(), "the shred ran; its caller must learn so");
    }

    /// tonic drops a handler whose client went away. The outcome of what
    /// that client started is still recorded.
    #[tokio::test]
    async fn a_caller_that_goes_away_does_not_take_the_outcome_with_it() {
        let t = trail(usize::MAX);
        let (started, running) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let effect = move || async move {
            started.send(()).unwrap();
            finished.await.unwrap();
            Ok::<_, Status>(())
        };
        let handler = tokio::spawn(audited(t.clone(), action("shred"), effect, |()| {
            "applied".into()
        }));
        running.await.unwrap();
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());
        finish
            .send(())
            .expect("the effect was dropped with its caller");
        for _ in 0..200 {
            if t.seen.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *t.seen.lock().unwrap(),
            ["requested: shred", "applied: shred"]
        );
    }

    /// A key group without a quorum does not answer a write. The trail
    /// says so rather than waiting with it.
    #[tokio::test(start_paused = true)]
    async fn an_operation_that_never_answers_is_recorded_as_unconfirmed() {
        let t = trail(usize::MAX);
        let err = audited(
            t.clone(),
            action("shred"),
            std::future::pending::<Result<(), Status>>,
            |()| "applied".into(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), Code::DeadlineExceeded);
        assert!(t.seen.lock().unwrap()[1].starts_with("failed, outcome unconfirmed"));
    }

    #[test]
    fn a_long_description_is_clipped_on_a_character_and_keeps_its_phase() {
        let mut long = action("shred");
        long.what = audit_text![Named(&"é".repeat(MAX_DESCRIPTION_BYTES))];
        let r = long.record(&"requested".into());
        assert!(r.description.len() <= MAX_DESCRIPTION_BYTES);
        assert!(r.description.starts_with("requested: é"));
        assert!(r.description.ends_with("[clipped]"));
    }

    /// The audit leader refuses a longer actor, which would leave that
    /// caller unable to shred at all.
    #[test]
    fn a_long_actor_is_clipped_to_what_the_audit_log_accepts() {
        let mut a = action("shred");
        a.actor = audit_text![Named(&"n".repeat(MAX_ACTOR_BYTES + 1))];
        assert_eq!(a.record(&"requested".into()).actor.len(), MAX_ACTOR_BYTES);
    }

    /// The place is held until the outcome is recorded, not until the
    /// caller goes away: a caller that resets its calls would otherwise
    /// queue them without limit.
    #[tokio::test]
    async fn a_caller_has_one_operation_in_progress_even_after_going_away() {
        let slots = InFlight::default();
        let mut a = action("shred");
        a.slot = Some(slots.enter("t".into()).unwrap());
        let (started, running) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let effect = move || async move {
            started.send(()).unwrap();
            finished.await.unwrap();
            Ok::<_, Status>(())
        };
        let handler = tokio::spawn(audited(trail(usize::MAX), a, effect, |()| "applied".into()));
        running.await.unwrap();
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());

        let err = slots.enter("t".into()).err().expect("a second place");
        assert_eq!(err.code(), Code::ResourceExhausted);
        assert!(slots.enter("other".into()).is_ok(), "callers are separate");

        finish.send(()).unwrap();
        for _ in 0..200 {
            if slots.enter("t".into()).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the place was never given up");
    }
}
