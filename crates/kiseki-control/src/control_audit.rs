//! I-A7 events on `ControlService`, recorded by route (a).
//!
//! `kiseki-control` may not depend on `kiseki-audit` (ADR-027, ADR-057,
//! `make arch-check`), so the recorder is injected, as the D28e
//! `RetentionHoldRegistry` is. The server implements it over the replicated
//! audit log's committed append.
//!
//! Ordering (D29d(d); `theorem.md` §4 (A), policy changes owed at once):
//! `Requested` is committed before the effect, and the effect is not
//! attempted if it cannot be. The outcome follows. ADR-057 §2b's
//! after-the-effect descriptor is not enough for an immediate class: a
//! crash between effect and record loses the record (architect verdict
//! 2026-12-21; ADR-057 amendment owed).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrDie;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::{Code, Status};
use tracing::Instrument;

use crate::retention::DurableHold;

/// What is done to a tenant's identity providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderChange {
    /// One is entered, or changed.
    Enter,
    /// The keys that one publishes now are taken.
    Keys,
    /// A key is taken away.
    TakeAwayKey,
    /// One is removed.
    Remove,
    /// What was issued before now ends.
    EndSessions,
    /// A keytab is entered.
    Keytab,
    /// Keys of a Kerberos service are taken away.
    TakeAwayServiceKeys,
}

/// A control-plane action that must be recorded. One variant per audited
/// class; the server maps each to an `AuditEventType` in one exhaustive
/// `match`, so a new variant does not compile until it is mapped.
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlAuditAction {
    /// A short-lived S3 key is given to somebody whom the tenant's identity provider vouched
    /// for (ADR-059 D4). It names what vouched, since the tenant's admin can enter a provider
    /// or a key of their own (`I-Acc10`), and not whom: that is sealed (`I-Acc8`).
    GiveSessionKey {
        /// Of which tenant.
        tenant: OrgId,
        /// The key.
        id: String,
        /// The provider that vouched.
        provider: String,
        /// The provider's name of the key that it signed with.
        signing_key: String,
    },
    /// The same for a pass, by which a client's own certificate says over NFS who it is
    /// (ADR-059 D3).
    GiveNfsPass {
        /// Of which tenant.
        tenant: OrgId,
        /// The pass.
        id: String,
        /// The provider that vouched.
        provider: String,
        /// The provider's name of the key that it signed with.
        signing_key: String,
    },
    /// Somebody comes over NFS with a Kerberos ticket (ADR-059 D3). It is recorded once.
    UseTicket {
        /// Of which tenant.
        tenant: OrgId,
        /// The ticket: the beginning of its digest.
        id: String,
        /// The provider whose realm it is.
        provider: String,
        /// Our number of the service's key that opened it.
        service_key: u64,
    },
    /// `SetRetentionHold` (a policy change).
    SetRetentionHold {
        /// The hold.
        hold: DurableHold,
        /// The tenant whose data it is on ([`crate::retention::RetentionHoldRegistry::hold_tenant`]).
        tenant: Option<OrgId>,
    },
    /// `ReleaseRetentionHold` (a policy change).
    ReleaseRetentionHold {
        /// The released hold.
        hold_id: String,
        /// Its scope, as this node knew it before the release; `None` if
        /// unknown (no such hold here, or a lagging follower).
        scope: Option<crate::retention::DurableHoldScope>,
        /// As for `SetRetentionHold`.
        tenant: Option<OrgId>,
    },
    /// `CreateNamespace` (a topology change; owner decision R1 rev 4).
    CreateNamespace {
        /// The namespace being created.
        namespace_id: String,
        /// The tenant that owns it.
        tenant: OrgId,
        /// How many shards it is created with.
        shards: usize,
        /// Who proposed it: the admin topology route, or a gateway's
        /// first touch of a new namespace.
        via: &'static str,
        /// The compliance tags it starts with, in words. Nothing sets them
        /// later.
        tags: String,
    },
    /// `RequestAccess`: a cluster admin asks for a tenant's data (I-T4).
    RequestAccess {
        /// The request.
        request_id: String,
        /// The tenant asked; `None` if the caller named no tenant id.
        tenant: Option<OrgId>,
        /// What it asks for: scope, level and duration, as stored.
        scope: String,
    },
    /// `ApproveAccess` or `DenyAccess`: the tenant's answer.
    AnswerAccess {
        /// The request.
        request_id: String,
        /// The tenant that answered.
        tenant: Option<OrgId>,
        /// Who had asked.
        requester: String,
        /// Whether it was granted.
        approve: bool,
        /// The reason given for a denial.
        reason: String,
    },
    /// `CreateAccessKey` or `RevokeAccessKey` (a policy change: who may act as
    /// the tenant over S3; ADR-058 D2). Never the secret.
    ChangeAccessKey {
        /// The tenant whose key it is.
        tenant: OrgId,
        /// The key's id, of the form that
        /// [`crate::access_keys::is_access_key_id`] takes.
        id: String,
        /// Revoked, or issued.
        revoke: bool,
    },
    /// `NameUnnamedObject` or `RemoveUnnamedObject` (ADR-059 D1): what a
    /// tenant's admin does by office to an object that no name leads to. Never
    /// the name.
    ChangeUnnamedObject {
        /// The tenant whose object it is.
        tenant: OrgId,
        /// Its namespace.
        namespace: kiseki_common::ids::NamespaceId,
        /// The object.
        object: kiseki_common::ids::CompositionId,
        /// Removed, or given a name.
        remove: bool,
    },
    /// `SetNamespaceRights` or `SetTenantRights` (a policy change: who may do
    /// what inside the tenant; ADR-059 D10). Never whom a list names.
    ChangeRights {
        /// The tenant whose rights they are.
        tenant: OrgId,
        /// The namespace whose list it is. `None`: the tenant's own settings.
        namespace: Option<kiseki_common::ids::NamespaceId>,
    },
    /// The rights list, mode, owner or group of one file or directory (a policy change;
    /// ADR-059 D10). Never its name, nor whom the list names.
    ChangeFileRights {
        /// The tenant whose file it is.
        tenant: OrgId,
        /// Its namespace.
        namespace: kiseki_common::ids::NamespaceId,
        /// The file.
        file: kiseki_common::ids::CompositionId,
        /// Which of them.
        what: FileRightsChange,
        /// Who does it, sealed under the tenant's key (`I-Acc8`).
        by: String,
    },
    /// `SetNamespacePolicy` of this service, or the same over S3 (a policy change: what
    /// narrows a bucket's rights; ADR-059 D9). Never whom or what it names.
    ChangePolicy {
        /// The tenant whose bucket it is.
        tenant: OrgId,
        /// The bucket.
        namespace: kiseki_common::ids::NamespaceId,
        /// Taken away, or set.
        remove: bool,
        /// Who does it, where the actor does not say: sealed under the tenant's key
        /// (`I-Acc8`).
        by: Option<String>,
    },
    /// `SetOperationRecords` (a policy change: which records are kept of what is done
    /// with the tenant's data; `I-NG7`).
    ChangeOperationRecords {
        /// The tenant whose records they are.
        tenant: OrgId,
        /// The switch.
        change: crate::operation_records::RecordsChange,
    },
    /// `SetLongestReadPin` (a policy change: how long a namespace may be kept as it was, for
    /// reading; `I-V4`).
    ChangeLongestPin {
        /// The tenant whose namespace it is.
        tenant: OrgId,
        /// The namespace.
        namespace: kiseki_common::ids::NamespaceId,
        /// In milliseconds. `None`: the default. 0: no pins.
        longest_ms: Option<u64>,
    },
    /// `KeepShards` (a policy change: which shards of a namespace are not merged; `I-L13`).
    KeepShards {
        /// The tenant whose namespace it is.
        tenant: OrgId,
        /// The namespace.
        namespace: kiseki_common::ids::NamespaceId,
        /// In per cent of each split ceiling. `None`: the default. 0: none are.
        below_pct: Option<u8>,
    },
    /// `SetShardBounds` (a policy change: how many shards the buckets have that a tenant's admin
    /// makes; `I-L10`).
    ChangeShardBounds {
        /// The tenant.
        tenant: OrgId,
        /// `None`: its admin makes none.
        bounds: Option<crate::first_shards::Bounds>,
    },
    /// `SetCompression` (a policy change: whether a tenant's data is compressed; `I-K14`).
    ChangeCompression {
        /// The tenant.
        tenant: OrgId,
        /// Whether it is.
        on: bool,
    },
    /// `SetCryptoBoundary` (a policy change: whether clients get the keys of a bucket's chunks;
    /// `I-NG6c`).
    ChangeCryptoBoundary {
        /// Whose bucket it is.
        tenant: OrgId,
        /// The bucket.
        namespace: kiseki_common::ids::NamespaceId,
        /// What is set.
        change: crate::crypto_boundary::Change,
    },
    /// `SetQuota` (a policy change: how much a tenant may take; `I-T2`).
    ChangeQuota {
        /// Whose limits.
        whose: crate::quotas::Whose,
        /// What they were.
        before: crate::quotas::Limits,
        /// What they are to be.
        after: crate::quotas::Limits,
    },
    /// `SetAdvisoryState` and `SetAdvisoryLimits` (a policy change: whether the advisory service is
    /// on, and how much a tenant may ask of it; `I-WA7`, `I-WA12`).
    ChangeAdvisoryPolicy {
        /// The tenant. `None`: the cluster.
        tenant: Option<OrgId>,
        /// What is changed.
        change: crate::advisory_policy::Change,
    },
    /// `SetCachePolicy` (a policy change: what clients may keep on their disks; `I-CC9`).
    ChangeCachePolicy {
        /// The tenant. `None`: the cluster.
        tenant: Option<OrgId>,
        /// What is changed.
        change: Vec<crate::cache_policy::Setting>,
    },
    /// `RecordKeyShare` (a policy change: the nodes take the tenant's keys with this share;
    /// ADR-028).
    RecordKeyShare {
        /// The tenant.
        tenant: OrgId,
        /// The proposal that it is in.
        proposal: uuid::Uuid,
    },
    /// `SetRecordLimits` (a policy change of the cluster: how long records are kept; `I-A8`).
    ChangeRecordLimits(crate::operation_records::RecordLimits),
    /// `SetRecordHold` (a policy change: whether a tenant's records may leave; `I-A8`).
    HoldRecords {
        /// The tenant whose records they are.
        tenant: OrgId,
        /// Who does it, and whose hold it is.
        by: crate::operation_records::RecordHolder,
        /// Set, or lifted.
        on: bool,
    },
    /// `SetRecordPipeline` (a policy change: whether a tenant's records wait for its receiver; `I-A8`).
    SetRecordPipeline {
        /// The tenant whose records they are.
        tenant: OrgId,
        /// On or off.
        on: bool,
    },
    /// `GiveUpRecords` (a policy change: records leave that the receiver never had; `I-A8`).
    GiveUpRecords {
        /// The tenant whose records they are.
        tenant: OrgId,
        /// Who wrote them.
        node: kiseki_common::ids::NodeId,
        /// What has them.
        segment: uuid::Uuid,
    },
    /// `ChangeIdentityProviders` (a policy change: whose word counts for who somebody
    /// is; ADR-059 D10). Never which provider.
    ChangeProviders {
        /// The tenant whose providers they are.
        tenant: OrgId,
        /// What is done.
        what: ProviderChange,
    },
    /// `ProposeForcedRemoval` (ADR-047 R3-13): a node is to be forced out although
    /// other voters are missing.
    ProposeForcedRemoval {
        /// The node.
        node: kiseki_common::ids::NodeId,
        /// Why.
        reason: String,
        /// How many shards it is forced out of.
        shards: usize,
    },
    /// `AnswerForcedRemoval`: another admin's answer.
    AnswerForcedRemoval {
        /// The request.
        number: u64,
        /// The node.
        node: kiseki_common::ids::NodeId,
        /// Yes or no.
        approve: bool,
    },
    /// `RegisterPeer` (a policy change: where data may be replicated).
    RegisterPeer {
        /// The peer site.
        site: String,
        /// Its endpoint.
        endpoint: String,
    },
    /// `SetMaintenanceMode`.
    SetMaintenanceMode {
        /// Entered, or left.
        enabled: bool,
    },
    /// `LogService.SetMaintenance`: one shard's log becomes read-only, or
    /// writable again (I-O6).
    SetShardMaintenance {
        /// The shard.
        shard: kiseki_common::ids::ShardId,
        /// The tenant whose shard it is.
        tenant: OrgId,
        /// Entered, or left.
        enabled: bool,
    },
    /// A namespace's placement policy (size-band pools, tier policy),
    /// which decides the pools its data goes to.
    SetNamespacePolicy {
        /// The namespace.
        namespace_id: String,
        /// The tenant that owns it.
        tenant: OrgId,
        /// The change, in words.
        change: String,
    },
    /// An organization, project, workload or namespace created with the policy
    /// (compliance tags, quota) it starts with. Nothing sets either later.
    CreateTenancy {
        /// `CreateOrganization`, `CreateProject`, `CreateWorkload` or
        /// `CreateNamespace`.
        rpc: &'static str,
        /// Its id.
        id: String,
        /// The organization it is, or belongs to.
        tenant: Option<OrgId>,
        /// The policy, in words.
        policy: String,
    },
}

/// What about the rights of a file is changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileRightsChange {
    /// Its whole list.
    List,
    /// Its mode.
    Mode,
    /// Its owner.
    Owner,
    /// Its group.
    Group,
}

/// Which record of an action this is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditPhase {
    /// Before the effect.
    Requested,
    /// The effect succeeded.
    Applied,
    /// The effect returned an error, with the reason. Not proof that it
    /// did not happen: the registry errs when a committed change was not
    /// confirmed on every node in time, so the record says "unconfirmed".
    Refused(String),
}

/// What the audit log says of an error. The tenant can get it, so it names no server and no address
/// (D39d). An error of these kinds can be that of a connection or of a Raft group, which do.
#[must_use]
pub fn reason(status: &Status) -> String {
    match status.code() {
        code @ (Code::Unavailable
        | Code::DeadlineExceeded
        | Code::Internal
        | Code::Unknown
        | Code::Cancelled
        | Code::ResourceExhausted
        | Code::DataLoss) => {
            tracing::warn!(?code, error = status.message(), "a recorded action failed");
            format!("{code:?}; the server's log says why")
        }
        _ => status.message().to_owned(),
    }
}

/// Commits control-plane audit records.
#[tonic::async_trait]
pub trait ControlAuditRecorder: Send + Sync {
    /// Commit one record, returning only once it is durable.
    ///
    /// # Errors
    /// Any `Status`; for `Requested` the caller then refuses the action.
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), Status>;
}

/// The actor name of this node's own gateway, which acts for all its
/// clients at once. No certificate identity has this form.
pub const GATEWAY_ACTOR: &str = "gateway";

/// How many actions the gateway may have in progress.
const GATEWAY_PLACES: usize = 16;

/// How long an action waits for its caller's earlier one.
const PLACE_WAIT: Duration = Duration::from_secs(10);

/// How long an effect may take. A Raft write waits for a quorum however
/// long that takes, and would keep its caller's place all that time.
/// Longer than the 10 s a namespace creation waits for every voter.
const EFFECT_LIMIT: Duration = Duration::from_secs(20);

/// One caller's place among the actions in progress. An action outlives
/// the request that started it, so without this a caller could start any
/// number and leave; they would share the audit log's window with every
/// other caller on the node. A caller has one place: its next action waits,
/// in the request, until the last has its outcome, and is refused after
/// `PLACE_WAIT`. So its actions also start in the order it sent them.
///
/// # Errors
/// `UNAVAILABLE` after that wait.
pub async fn place(actor: &str) -> Result<OwnedSemaphorePermit, Status> {
    let places = if actor == GATEWAY_ACTOR {
        GATEWAY_PLACES
    } else {
        1
    };
    place_among(actor, places).await
}

/// The same for a caller that may have `places` actions in progress, always the same
/// number.
///
/// # Errors
/// As [`place`].
pub async fn place_among(actor: &str, places: usize) -> Result<OwnedSemaphorePermit, Status> {
    static PLACES: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> = LazyLock::new(Mutex::default);
    let of_the_caller = {
        let mut all = PLACES.lock().lock_or_die("control_audit.places");
        // A place held or waited for holds its semaphore too.
        all.retain(|_, s| Arc::strong_count(s) > 1);
        Arc::clone(
            all.entry(actor.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(places))),
        )
    };
    tokio::time::timeout(PLACE_WAIT, of_the_caller.acquire_owned())
        .await
        .map_err(|_| {
            Status::unavailable("an earlier action by this caller is unfinished; not attempted")
        })?
        .map_err(|e| Status::internal(e.to_string()))
}

/// Run `effect` under audit: `Requested` first (refused with `UNAVAILABLE`
/// if it cannot commit), then the outcome. An outcome that fails to commit
/// is logged: the effect has happened, and the trail shows the request.
///
/// All three run in a task of their own, so a caller that disconnects or
/// times out does not take the outcome record with it. `actor` may have one
/// action in progress ([`place`]). An effect that has not answered within
/// [`EFFECT_LIMIT`] is recorded, and returned, as unconfirmed.
///
/// # Errors
/// `UNAVAILABLE`, with `effect` never called, if `Requested` does not
/// commit or an earlier action is unfinished; `DEADLINE_EXCEEDED` if
/// `effect` did not answer; otherwise `effect`'s own error.
pub async fn audited<T, Fut>(
    recorder: Arc<dyn ControlAuditRecorder>,
    actor: String,
    action: ControlAuditAction,
    effect: impl FnOnce() -> Fut + Send + 'static,
) -> Result<T, Status>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, Status>> + Send + 'static,
{
    let place = place(&actor).await?;
    let work = async move {
        let _place = place;
        recorder
            .commit(&actor, &action, &AuditPhase::Requested)
            .await
            .map_err(|e| {
                Status::unavailable(format!(
                    "audit log: {}; {action:?} not attempted",
                    e.message()
                ))
            })?;
        let result = tokio::time::timeout(EFFECT_LIMIT, effect())
            .await
            .unwrap_or_else(|_| {
                Err(Status::deadline_exceeded(format!(
                    "no answer in {EFFECT_LIMIT:?}; it may still take effect"
                )))
            });
        let phase = match &result {
            Ok(_) => AuditPhase::Applied,
            Err(s) => AuditPhase::Refused(reason(s)),
        };
        if let Err(e) = recorder.commit(&actor, &action, &phase).await {
            tracing::warn!(
                error = %e,
                action = ?action,
                "audit: outcome record failed; the trail shows the request with no outcome",
            );
        }
        result
    };
    tokio::spawn(work.in_current_span())
        .await
        .unwrap_or_else(|e| Err(Status::internal(format!("outcome unconfirmed: {e}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// D39d: a tenant gets its trail, and an error of a connection names a server.
    #[test]
    fn a_trail_says_why_without_naming_a_server() {
        let at = "connect to 10.0.0.7:9300: refused";
        for code in [
            Code::Unavailable,
            Code::DeadlineExceeded,
            Code::Internal,
            Code::Unknown,
            Code::Cancelled,
            Code::ResourceExhausted,
            Code::DataLoss,
        ] {
            let told = reason(&Status::new(code, at));
            assert_eq!(told, format!("{code:?}; the server's log says why"));
        }
        let refused = Status::not_found("no such hold");
        assert_eq!(reason(&refused), "no such hold");
    }

    #[tokio::test]
    async fn the_outcome_on_record_names_no_server() {
        let phases = Arc::new(Phases::default());
        let action = ControlAuditAction::SetRecordPipeline {
            tenant: OrgId(uuid::Uuid::nil()),
            on: true,
        };
        let recorder: Arc<dyn ControlAuditRecorder> = Arc::clone(&phases) as _;
        let failed = audited(recorder, "a".to_owned(), action, || async {
            Err::<(), _>(Status::unavailable("10.0.0.7"))
        });
        assert_eq!(failed.await.unwrap_err().message(), "10.0.0.7");
        let seen = phases.0.lock().unwrap();
        assert!(
            matches!(&seen[1], AuditPhase::Refused(why) if !why.contains("10.0")),
            "{seen:?}"
        );
    }

    #[derive(Default)]
    struct Phases(Mutex<Vec<AuditPhase>>);

    #[tonic::async_trait]
    impl ControlAuditRecorder for Phases {
        async fn commit(
            &self,
            _: &str,
            _: &ControlAuditAction,
            phase: &AuditPhase,
        ) -> Result<(), Status> {
            self.0.lock().unwrap().push(phase.clone());
            Ok(())
        }
    }

    /// A log whose commits wait for `open`, then succeed.
    struct Stalled {
        open: tokio::sync::Semaphore,
        waiting: std::sync::atomic::AtomicUsize,
    }

    #[tonic::async_trait]
    impl ControlAuditRecorder for Stalled {
        async fn commit(
            &self,
            _: &str,
            _: &ControlAuditAction,
            _: &AuditPhase,
        ) -> Result<(), Status> {
            use std::sync::atomic::Ordering::SeqCst;
            self.waiting.fetch_add(1, SeqCst);
            let _open = self.open.acquire().await.unwrap();
            self.waiting.fetch_sub(1, SeqCst);
            Ok(())
        }
    }

    /// Actions started and abandoned do not pile up: a caller has one in
    /// progress, another caller is not held up by it, and what the first
    /// sent last takes effect last.
    #[tokio::test]
    async fn a_caller_has_one_action_in_progress() {
        use std::sync::atomic::Ordering::SeqCst;
        let log = Arc::new(Stalled {
            open: tokio::sync::Semaphore::new(0),
            waiting: std::sync::atomic::AtomicUsize::new(0),
        });
        let state = Arc::new(Mutex::new(Vec::new()));
        let toggle = |actor: &str, enabled: bool| {
            let state = Arc::clone(&state);
            tokio::spawn(audited(
                Arc::clone(&log) as Arc<dyn ControlAuditRecorder>,
                actor.to_owned(),
                ControlAuditAction::SetMaintenanceMode { enabled },
                move || async move {
                    state.lock().unwrap().push(enabled);
                    Ok::<_, Status>(())
                },
            ))
        };
        let settle = || tokio::time::sleep(std::time::Duration::from_millis(50));
        for _ in 0..20 {
            let abandoned = toggle("CN=mallory", true);
            settle().await;
            abandoned.abort();
        }
        assert_eq!(log.waiting.load(SeqCst), 1, "abandoned actions pile up");
        let last = toggle("CN=mallory", false);
        let other = toggle("CN=alice", true);
        settle().await;
        assert_eq!(log.waiting.load(SeqCst), 2, "another caller is held up");
        log.open.add_permits(2);
        last.await.unwrap().unwrap();
        other.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.len(), 3, "{state:?}");
        assert_eq!(state.last(), Some(&false), "{state:?}");
    }

    /// A Raft write without a quorum never answers. It must not keep its
    /// caller from doing anything else.
    #[tokio::test(start_paused = true)]
    async fn an_effect_that_never_answers_gives_up_its_place() {
        let trail = Arc::new(Phases::default());
        let act = |effect: bool| {
            audited(
                Arc::clone(&trail) as Arc<dyn ControlAuditRecorder>,
                "CN=stuck".to_owned(),
                ControlAuditAction::SetMaintenanceMode { enabled: true },
                move || async move {
                    if !effect {
                        std::future::pending::<()>().await;
                    }
                    Ok::<_, Status>(())
                },
            )
        };
        let start = tokio::time::Instant::now();
        let stuck = tokio::spawn(act(false));
        tokio::time::sleep(Duration::from_millis(1)).await;
        // Refused, not left waiting, and nothing recorded for it.
        let err = act(true).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(trail.0.lock().unwrap().len(), 1);
        let err = stuck.await.unwrap().unwrap_err();
        assert_eq!(err.code(), tonic::Code::DeadlineExceeded);
        act(true).await.expect("the place is free again");
        assert!(start.elapsed() < Duration::from_secs(30), "held too long");
        let seen = trail.0.lock().unwrap();
        assert!(matches!(seen[1], AuditPhase::Refused(_)), "{seen:?}");
        assert_eq!(seen[3], AuditPhase::Applied);
    }

    /// tonic drops a handler whose client went away. The outcome of what
    /// that client started is still recorded.
    #[tokio::test]
    async fn a_caller_that_goes_away_does_not_take_the_outcome_with_it() {
        let trail = Arc::new(Phases::default());
        let (started, running) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let effect = move || async move {
            started.send(()).unwrap();
            finished.await.unwrap();
            Ok::<_, Status>(())
        };
        let handler = tokio::spawn(audited(
            trail.clone(),
            "CN=alice".into(),
            ControlAuditAction::SetMaintenanceMode { enabled: true },
            effect,
        ));
        running.await.unwrap();
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());
        finish
            .send(())
            .expect("the effect was dropped with its caller");
        for _ in 0..200 {
            if trail.0.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            *trail.0.lock().unwrap(),
            [AuditPhase::Requested, AuditPhase::Applied]
        );
    }
}
