//! I-A7: the one consumer of `kiseki_control::control_audit` (ADR-057 §2b's
//! single mapping, committed before the effect per D29d(d)).
//!
//! Every [`ControlAuditAction`] maps to an `AuditEventType` in one
//! exhaustive `match`, so a new action does not compile until it is mapped.

use kiseki_audit::{audit_text, AuditText, Named, Principal, Reported, Typed};
use std::sync::Arc;

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_audit::AuditOps;
use kiseki_common::advisory::Priority;
use kiseki_common::ids::{NodeId, OrgId, SequenceNumber};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_control::advisory_policy::{Bound, Change};
use kiseki_control::cache_policy::Setting;
use kiseki_control::control_audit::{
    AuditPhase, ControlAuditAction, ControlAuditRecorder, FileRightsChange, ProviderChange,
};
use kiseki_control::operation_records::{RecordHolder, RecordsChange};
use kiseki_control::quotas::{Limits, Whose};
use kiseki_control::retention::DurableHoldScope;

/// Records control-plane actions in the cluster audit log through its
/// committed append.
pub(crate) struct ControlAuditLog {
    audit: Arc<dyn AuditOps + Send + Sync>,
    node_id: u64,
}

impl ControlAuditLog {
    pub(crate) fn new(audit: Arc<dyn AuditOps + Send + Sync>, node_id: u64) -> Self {
        Self { audit, node_id }
    }
}

/// What is written for a bucket whose id is not known.
pub(crate) const A_BUCKET: &str = "a bucket, by its name";

/// What a hold is on. A bucket's name is its tenant's, so the record has an id or no more than
/// that there was a name (`I-T4`).
fn held_bucket(ns: &str) -> AuditText {
    match uuid::Uuid::parse_str(ns) {
        Ok(_) => audit_text!["namespace ", Named(ns)],
        Err(_) => A_BUCKET.into(),
    }
}

/// The event an action's record is: type, tenant and description.
///
/// A hold is attributed to the tenant whose data it is on, so the record
/// lands in that tenant's shard and its export. One on a namespace the
/// control plane does not know is system-scoped.
#[allow(
    clippy::too_many_lines,
    reason = "one exhaustive match: a new action must be mapped here"
)]
pub(crate) fn describe(
    action: &ControlAuditAction,
    phase: &AuditPhase,
) -> (AuditEventType, Option<OrgId>, AuditText) {
    let outcome = match phase {
        AuditPhase::Requested => "requested".into(),
        AuditPhase::Applied => "applied".into(),
        // The registry errs both when it refused and when a committed
        // change was not confirmed in time (adversary review F2), so the
        // record does not claim the change did not happen.
        AuditPhase::Refused(why) => audit_text!["failed, outcome unconfirmed: ", Reported(why)],
    };
    match action {
        ControlAuditAction::SetRetentionHold { hold: h, tenant } => {
            let scope = match &h.scope {
                DurableHoldScope::Org(org) => audit_text!["org ", org],
                DurableHoldScope::Namespace(ns) => held_bucket(ns),
            };
            (
                AuditEventType::PolicyChange,
                *tenant,
                audit_text![
                    "SetRetentionHold ",
                    Named(&h.hold_id),
                    " on ",
                    scope,
                    " (ttl ",
                    h.ttl_seconds,
                    "s, reason ",
                    Typed(&h.reason),
                    "): ",
                    outcome
                ],
            )
        }
        ControlAuditAction::ReleaseRetentionHold {
            hold_id,
            scope,
            tenant,
        } => {
            let on = match scope {
                Some(DurableHoldScope::Org(org)) => audit_text![" on org ", org],
                Some(DurableHoldScope::Namespace(ns)) => audit_text![" on ", held_bucket(ns)],
                None => AuditText::default(),
            };
            (
                AuditEventType::PolicyChange,
                // In the trail its hold was set in (review F3).
                *tenant,
                audit_text!["ReleaseRetentionHold ", Named(hold_id), on, ": ", outcome],
            )
        }
        // A topology change (route (a), R1 rev 4), in the owning tenant's
        // trail: `A_export` (`TheoremClauses.lean`) requires every event
        // touching tenant t to be recoverable from t's export, and a
        // namespace's shards are t's (`ShardId := TenantId × Nat`).
        ControlAuditAction::CreateNamespace {
            namespace_id,
            tenant,
            shards,
            via,
            tags,
        } => (
            AuditEventType::AdminAction,
            Some(*tenant),
            audit_text![
                "CreateNamespace ",
                Named(namespace_id),
                " (",
                *shards,
                " shards, via ",
                *via,
                ", ",
                Named(tags),
                "): ",
                outcome
            ],
        ),
        // I-T4: access to a tenant's data, in that tenant's trail.
        ControlAuditAction::RequestAccess {
            request_id,
            tenant,
            scope,
        } => (
            AuditEventType::AdminAction,
            *tenant,
            audit_text![
                "RequestAccess ",
                Named(request_id),
                " to ",
                Named(scope),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::AnswerAccess {
            request_id,
            tenant,
            requester,
            approve,
            reason,
        } => (
            AuditEventType::AdminAction,
            *tenant,
            audit_text![
                if *approve {
                    "ApproveAccess "
                } else {
                    "DenyAccess "
                },
                Named(request_id),
                " of ",
                Typed(requester),
                if reason.is_empty() {
                    AuditText::default()
                } else {
                    audit_text![" (reason ", Typed(reason), ")"]
                },
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::ChangeAccessKey { tenant, id, revoke } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            audit_text![
                if *revoke {
                    "RevokeAccessKey "
                } else {
                    "CreateAccessKey "
                },
                Named(id),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::GiveSessionKey {
            tenant,
            id,
            provider,
            signing_key,
        } => (
            AuditEventType::AuthSuccess,
            Some(*tenant),
            audit_text![
                "S3 session key ",
                Named(id),
                ", vouched for by ",
                Named(provider),
                " with the signing key ",
                Named(signing_key),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::GiveNfsPass {
            tenant,
            id,
            provider,
            signing_key,
        } => (
            AuditEventType::AuthSuccess,
            Some(*tenant),
            audit_text![
                "NFS pass ",
                Named(id),
                ", vouched for by ",
                Named(provider),
                " with the signing key ",
                Named(signing_key),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::UseTicket {
            tenant,
            id,
            provider,
            service_key,
        } => (
            AuditEventType::AuthSuccess,
            Some(*tenant),
            audit_text![
                "Kerberos ticket ",
                Named(id),
                " of the realm of ",
                Named(provider),
                ", opened with the service key ",
                service_key,
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::ChangeUnnamedObject {
            tenant,
            namespace,
            object,
            remove,
        } => (
            AuditEventType::AdminAction,
            Some(*tenant),
            audit_text![
                if *remove {
                    "RemoveUnnamedObject "
                } else {
                    "NameUnnamedObject "
                },
                object,
                " in namespace ",
                namespace,
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::ChangeRights { tenant, namespace } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            if let Some(namespace) = namespace {
                audit_text!["SetNamespaceRights on namespace ", namespace, ": ", outcome]
            } else {
                audit_text!["SetTenantRights: ", outcome]
            },
        ),
        ControlAuditAction::ChangePolicy {
            tenant,
            namespace,
            remove,
            by,
        } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            audit_text![
                "bucket policy of namespace ",
                namespace,
                if *remove { " removed" } else { " set" },
                if by.is_some() { " by " } else { "" },
                Named(by.as_deref().unwrap_or_default()),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::ChangeFileRights {
            tenant,
            namespace,
            file,
            what,
            by,
        } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            audit_text![
                match what {
                    FileRightsChange::List => "rights list",
                    FileRightsChange::Mode => "mode",
                    FileRightsChange::Owner => "owner",
                    FileRightsChange::Group => "group",
                },
                " of file ",
                file,
                " in namespace ",
                namespace,
                " changed by ",
                Named(by),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::ChangeOperationRecords { tenant, change } => {
            let (which, on) = match change {
                RecordsChange::First(on) => ("nothing is done without a record", on),
                RecordsChange::Reads(on) | RecordsChange::ReadsIn(_, on) => {
                    ("reads are recorded", on)
                }
            };
            let on = if *on { ", on" } else { ", off" };
            let text = if let RecordsChange::ReadsIn(namespace, _) = change {
                audit_text![
                    "SetOperationRecords, ",
                    which,
                    " in namespace ",
                    namespace,
                    on,
                    ": ",
                    outcome
                ]
            } else {
                audit_text!["SetOperationRecords, ", which, on, ": ", outcome]
            };
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeLongestPin {
            tenant,
            namespace,
            longest_ms,
        } => {
            let longest =
                longest_ms.map_or_else(|| audit_text!["the default"], |ms| audit_text![ms, " ms"]);
            let text = audit_text![
                "SetLongestReadPin of namespace ",
                namespace,
                ", ",
                longest,
                ": ",
                outcome
            ];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::KeepShards {
            tenant,
            namespace,
            below_pct,
        } => {
            let below = below_pct.map_or_else(
                || audit_text!["as the cluster"],
                |pct| audit_text!["below ", u64::from(pct), " per cent"],
            );
            let text = audit_text![
                "KeepShards of namespace ",
                namespace,
                ", ",
                below,
                ": ",
                outcome
            ];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeShardBounds { tenant, bounds } => {
            let bounds = bounds.map_or_else(
                || audit_text!["none"],
                |of| audit_text!["min=", u64::from(of.min), ", max=", u64::from(of.max)],
            );
            let text = audit_text!["SetShardBounds, ", bounds, ": ", outcome];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeQuota {
            whose,
            before,
            after,
        } => {
            let of = match whose {
                Whose::Ceiling(_) => audit_text!["the ceiling"],
                Whose::Tenant(_) => audit_text!["the tenant's own"],
                Whose::Namespace(_, namespace) => audit_text!["namespace ", namespace],
            };
            let limits = |l: &Limits| {
                audit_text![
                    l.capacity,
                    " bytes, ",
                    l.data_ops,
                    " data and ",
                    l.metadata_ops,
                    " metadata operations a second"
                ]
            };
            let (before, after) = (limits(before), limits(after));
            let text = audit_text![
                "SetQuota, ",
                of,
                ", from ",
                before,
                " to ",
                after,
                " (0: no limit): ",
                outcome
            ];
            (AuditEventType::PolicyChange, Some(whose.tenant()), text)
        }
        ControlAuditAction::ChangeCompression { tenant, on } => {
            let what = if *on {
                "SetCompression, on: "
            } else {
                "SetCompression, off: "
            };
            let text = audit_text![what, outcome];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeCryptoBoundary {
            tenant,
            namespace,
            change,
        } => {
            use kiseki_control::crypto_boundary::Change;
            let what = match change {
                Change::BestEffort(true) => "crypto_shred_policy to best_effort: ",
                Change::BestEffort(false) => "crypto_shred_policy to enforced: ",
                Change::Trusted(true) => "crypto_boundary to TrustedCompute: ",
                Change::Trusted(false) => "crypto_boundary to ServerOnly: ",
            };
            let text = audit_text![
                "SetCryptoBoundary, bucket ",
                *namespace,
                ", ",
                what,
                outcome
            ];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeAdvisoryPolicy { tenant, change } => {
            let whose = if tenant.is_some() {
                "the tenant"
            } else {
                "the cluster"
            };
            let text = match change {
                Change::State(to) => audit_text!["SetAdvisoryState of ", whose, ", ", to.name()],
                Change::Amounts(amounts) => {
                    let start = audit_text!["SetAdvisoryLimits of ", whose];
                    amounts.iter().fold(start, |text, (of, to)| {
                        let to =
                            to.map_or_else(|| audit_text!["the default"], |to| audit_text![to]);
                        audit_text![text, ", ", of.name(), " ", to]
                    })
                }
                Change::Bounds(all) => {
                    let start = audit_text!["SetAdvisoryBounds of ", whose];
                    all.iter().fold(start, |text, bound| match bound {
                        Bound::Priority(to) => {
                            let to = to.map_or("the default", Priority::name);
                            audit_text![text, ", highest priority ", to]
                        }
                        Bound::Profiles(None) => audit_text![text, ", profiles the default"],
                        Bound::Profiles(Some(to)) => to
                            .each()
                            .fold(audit_text![text, ", profiles"], |text, one| {
                                audit_text![text, " ", one.name()]
                            }),
                    })
                }
            };
            let text = audit_text![text, ": ", outcome];
            (AuditEventType::PolicyChange, *tenant, text)
        }
        ControlAuditAction::ChangeCachePolicy { tenant, change } => {
            let whose = if tenant.is_some() {
                "the tenant"
            } else {
                "the cluster"
            };
            let start = audit_text!["SetCachePolicy of ", whose];
            let text = change.iter().fold(start, |text, setting| {
                audit_text![text, ", ", cache_setting(setting)]
            });
            let text = audit_text![text, ": ", outcome];
            (AuditEventType::PolicyChange, *tenant, text)
        }
        ControlAuditAction::RecordKeyShare { tenant, proposal } => {
            let text = audit_text!["RecordKeyShare of the proposal ", *proposal, ": ", outcome];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeRecordLimits(to) => {
            let whose = to.node.map_or_else(
                || audit_text!["the cluster"],
                |node| audit_text!["node ", node.0],
            );
            let kept = to.kept_ms.map(|ms| audit_text![", kept for ", ms, " ms"]);
            let share = to.share_ppm;
            let share = share.map(|ppm| audit_text![", ", ppm, " millionths of a node"]);
            let events = to.events_kept_ms;
            let events = events.map(|ms| audit_text![", events kept for ", ms, " ms"]);
            let nothing = || audit_text![""];
            let text = audit_text![
                "SetRecordLimits of ",
                whose,
                kept.unwrap_or_else(nothing),
                share.unwrap_or_else(nothing),
                events.unwrap_or_else(nothing),
                ": ",
                outcome
            ];
            (AuditEventType::PolicyChange, None, text)
        }
        ControlAuditAction::HoldRecords { tenant, by, on } => {
            let by = match by {
                RecordHolder::Tenant => "the tenant's",
                RecordHolder::Cluster => "the cluster's",
            };
            let on = if *on { ", on" } else { ", off" };
            let text = audit_text!["SetRecordHold, ", by, on, ": ", outcome];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::SetRecordPipeline { tenant, on } => {
            let on = if *on { "on" } else { "off" };
            let text = audit_text!["SetRecordPipeline, ", on, ": ", outcome];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::GiveUpRecords {
            tenant,
            node,
            segment,
        } => {
            let text = audit_text![
                "GiveUpRecords, segment ",
                *segment,
                " of node ",
                *node,
                ": ",
                outcome
            ];
            (AuditEventType::PolicyChange, Some(*tenant), text)
        }
        ControlAuditAction::ChangeProviders { tenant, what } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            audit_text![
                "ChangeIdentityProviders, ",
                match what {
                    ProviderChange::Enter => "one entered or changed",
                    ProviderChange::Keys => "published keys taken",
                    ProviderChange::TakeAwayKey => "a key taken away",
                    ProviderChange::Remove => "one removed",
                    ProviderChange::EndSessions => "sessions ended",
                    ProviderChange::Keytab => "a keytab entered",
                    ProviderChange::TakeAwayServiceKeys => "Kerberos keys taken away",
                },
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::ProposeForcedRemoval {
            node,
            reason,
            shards,
        } => (
            AuditEventType::AdminAction,
            None,
            audit_text![
                "ProposeForcedRemoval of node ",
                node,
                " out of ",
                *shards,
                " shards (acknowledged writes can be lost; reason ",
                Typed(reason),
                "): ",
                outcome
            ],
        ),
        ControlAuditAction::AnswerForcedRemoval {
            number,
            node,
            approve,
        } => (
            AuditEventType::AdminAction,
            None,
            audit_text![
                if *approve {
                    "ApproveForcedRemoval "
                } else {
                    "RefuseForcedRemoval "
                },
                *number,
                " of node ",
                node,
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::RegisterPeer { site, endpoint } => (
            AuditEventType::PolicyChange,
            None,
            audit_text![
                "RegisterPeer ",
                Typed(site),
                " at ",
                Typed(endpoint),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::SetMaintenanceMode { enabled } => (
            AuditEventType::MaintenanceMode,
            None,
            audit_text!["SetMaintenanceMode enabled=", *enabled, ": ", outcome],
        ),
        ControlAuditAction::SetNamespacePolicy {
            namespace_id,
            tenant,
            change,
        } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            audit_text![
                "SetNamespacePolicy ",
                Named(namespace_id),
                " ",
                Named(change),
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::SetShardMaintenance {
            shard,
            tenant,
            enabled,
        } => (
            AuditEventType::MaintenanceMode,
            Some(*tenant),
            audit_text![
                "SetShardMaintenance ",
                shard,
                " log read-only=",
                *enabled,
                ": ",
                outcome
            ],
        ),
        ControlAuditAction::CreateTenancy { tenant, policy } => (
            AuditEventType::PolicyChange,
            Some(*tenant),
            audit_text![
                "CreateOrganization ",
                *tenant,
                " (",
                Named(policy),
                "): ",
                outcome
            ],
        ),
        ControlAuditAction::ReadNamespaces { tenant, request_id } => (
            AuditEventType::AdminAction,
            Some(*tenant),
            audit_text![
                "ListNamespaces under access request ",
                Named(request_id),
                ": ",
                outcome
            ],
        ),
    }
}

/// As [`describe`] says. What the cluster does for itself, such as to make the namespace of the audit
/// log's segments, is of no tenant: nobody could read it in a stream of [`OrgId::CLUSTER`].
fn event_of(
    action: &ControlAuditAction,
    phase: &AuditPhase,
) -> (AuditEventType, Option<OrgId>, AuditText) {
    let (event_type, tenant, text) = describe(action, phase);
    (event_type, tenant.filter(|t| *t != OrgId::CLUSTER), text)
}

#[tonic::async_trait]
impl ControlAuditRecorder for ControlAuditLog {
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), tonic::Status> {
        let (event_type, tenant_id, description) = event_of(action, phase);
        self.audit
            .append_committed(AuditEvent {
                sequence: SequenceNumber(0),
                timestamp: DeltaTimestamp {
                    hlc: HybridLogicalClock {
                        physical_ms: 0,
                        logical: 0,
                        node_id: NodeId(self.node_id),
                    },
                    wall: WallTime {
                        millis_since_epoch: 0,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ntp,
                },
                event_type,
                tenant_id,
                actor: audit_text![Principal(actor)],
                description,
                origin_node: None,
            })
            .await
            .map_err(|e| tonic::Status::unavailable(e.to_string()))
    }
}

/// `LogService.SetMaintenance` under audit (I-A7, route (a)).
pub(crate) struct ShardMaintenanceAudit(pub(crate) Arc<dyn ControlAuditRecorder>);

#[tonic::async_trait]
impl kiseki_log::grpc::MaintenanceRecorder for ShardMaintenanceAudit {
    async fn recorded(
        &self,
        peer_cert: Option<Vec<u8>>,
        shard: kiseki_common::ids::ShardId,
        tenant: OrgId,
        enabled: bool,
        change: kiseki_log::grpc::MaintenanceChange,
    ) -> Result<(), tonic::Status> {
        use kiseki_transport::roles::{cluster_role_id, ROLE_FABRIC};
        let actor = match peer_cert {
            None => "unauthenticated (no TLS)".to_owned(),
            Some(c) => cluster_role_id(&c, ROLE_FABRIC).map_or_else(
                || "a certificate with no storage-node role".to_owned(),
                |id| format!("{ROLE_FABRIC}/{id}"),
            ),
        };
        kiseki_control::control_audit::audited(
            Arc::clone(&self.0),
            actor,
            ControlAuditAction::SetShardMaintenance {
                shard,
                tenant,
                enabled,
            },
            move || change,
        )
        .await
    }
}

/// One thing that a change of the cache's policy sets.
fn cache_setting(setting: &Setting) -> AuditText {
    let switch = |on: Option<bool>| match on {
        None => "the default",
        Some(true) => "on",
        Some(false) => "off",
    };
    let number = |to: Option<u64>, unit: &'static str| {
        to.map_or_else(|| audit_text!["the default"], |to| audit_text![to, unit])
    };
    match *setting {
        Setting::Enabled(on) => audit_text!["the cache ", switch(on)],
        Setting::Modes(None) => audit_text!["modes the default"],
        Setting::Modes(Some(modes)) => {
            let all = [
                (modes.pinned, " pinned"),
                (modes.organic, " organic"),
                (modes.bypass, " bypass"),
            ];
            let has = all.into_iter().filter(|(has, _)| *has);
            has.fold(audit_text!["modes"], |text, (_, name)| {
                audit_text![text, name]
            })
        }
        Setting::MaxBytes(to) => audit_text!["at most ", number(to, " bytes for a mount")],
        Setting::TtlMs(to) => audit_text!["metadata for ", number(to, " ms")],
        Setting::Staging(on) => audit_text!["staging ", switch(on)],
    }
}

/// A task that ends with whoever waits for it. A first touch runs on the
/// Raft runtime; without this, one whose client has gone would keep its
/// turn in the gateway's queue. What `audited` has started still finishes.
pub(crate) struct AbortOnDrop<T>(pub(crate) tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The error a non-leader returns for an audited control-plane write. It
/// names the forward so callers that retry on the leader (HTTP 421) still do.
pub(crate) const NOT_LEADER: &str =
    "not the control-plane leader: forward request to the leader; not attempted";

/// I-A7, route (a) for a topology change (owner decision R1 rev 4): commit
/// `requested` before `submit` runs, and refuse without running it if that
/// record cannot commit; record the outcome after.
///
/// Only the control-plane leader records and submits. A non-leader's write
/// would be refused by Raft anyway, so it is refused here first, unrecorded:
/// nothing was attempted. With no recorder (tests, a node with no audit log)
/// `submit` runs unrecorded.
///
/// # Errors
/// [`NOT_LEADER`]; `audit log: …; … not attempted` if `requested` does not
/// commit; otherwise `submit`'s error.
pub(crate) async fn topology_change_audited<T, F, Fut>(
    recorder: Option<Arc<dyn ControlAuditRecorder>>,
    leads: bool,
    actor: &str,
    action: ControlAuditAction,
    submit: F,
) -> Result<T, std::io::Error>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, std::io::Error>> + Send + 'static,
{
    let Some(recorder) = recorder else {
        return submit().await;
    };
    if !leads {
        return Err(std::io::Error::other(NOT_LEADER));
    }
    kiseki_control::control_audit::audited(recorder, actor.to_owned(), action, || async {
        submit()
            .await
            .map_err(|e| tonic::Status::internal(e.to_string()))
    })
    .await
    .map_err(|s| std::io::Error::other(s.message().to_owned()))
}

#[cfg(test)]
mod topology_audit_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// Records each phase; fails every commit when `fail` is set.
    #[derive(Default)]
    struct Phases {
        seen: Mutex<Vec<AuditPhase>>,
        fail: bool,
    }

    #[tonic::async_trait]
    impl ControlAuditRecorder for Phases {
        async fn commit(
            &self,
            _: &str,
            _: &ControlAuditAction,
            phase: &AuditPhase,
        ) -> Result<(), tonic::Status> {
            if self.fail {
                return Err(tonic::Status::unavailable("down"));
            }
            self.seen.lock().unwrap().push(phase.clone());
            Ok(())
        }
    }

    fn action() -> ControlAuditAction {
        ControlAuditAction::CreateNamespace {
            namespace_id: "ns".into(),
            tenant: OrgId(uuid::Uuid::from_u128(1)),
            shards: 1,
            via: "test",
            tags: String::new(),
        }
    }

    /// First touches that stall hold the gateway's places. Those queued
    /// behind them leave with their clients, so a later one gets a turn.
    #[tokio::test]
    async fn abandoned_first_touches_leave_the_gateways_queue() {
        use std::sync::atomic::AtomicUsize;
        struct Quiet;
        #[tonic::async_trait]
        impl ControlAuditRecorder for Quiet {
            async fn commit(
                &self,
                _: &str,
                _: &ControlAuditAction,
                _: &AuditPhase,
            ) -> Result<(), tonic::Status> {
                Ok(())
            }
        }
        let ran = Arc::new(AtomicUsize::new(0));
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let touch = || {
            let (ran, go) = (Arc::clone(&ran), Arc::clone(&go));
            AbortOnDrop(tokio::spawn(topology_change_audited(
                Some(Arc::new(Quiet) as Arc<dyn ControlAuditRecorder>),
                true,
                kiseki_control::control_audit::GATEWAY_ACTOR,
                ControlAuditAction::SetMaintenanceMode { enabled: true },
                move || async move {
                    ran.fetch_add(1, Ordering::SeqCst);
                    let _ = go.acquire().await;
                    Ok::<_, std::io::Error>(())
                },
            )))
        };
        let settle = || tokio::time::sleep(std::time::Duration::from_millis(50));
        let clients: Vec<_> = (0..100).map(|_| touch()).collect();
        settle().await;
        assert_eq!(ran.load(Ordering::SeqCst), 16, "the gateway's places");
        drop(clients);
        let mut last = touch();
        settle().await;
        go.add_permits(1);
        (&mut last.0).await.unwrap().unwrap();
        settle().await;
        assert_eq!(ran.load(Ordering::SeqCst), 17, "an abandoned one ran");
    }

    /// I-A7: the record is committed before the change is proposed.
    #[tokio::test]
    async fn a_topology_change_is_recorded_before_and_after() {
        let rec = Arc::new(Phases::default());
        let ran = Arc::new(AtomicBool::new(false));
        let (seen, flag) = (rec.clone(), ran.clone());
        let r = topology_change_audited(
            Some(rec.clone()),
            true,
            "admin",
            action(),
            move || async move {
                assert_eq!(*seen.seen.lock().unwrap(), vec![AuditPhase::Requested]);
                flag.store(true, Ordering::SeqCst);
                Ok::<u32, std::io::Error>(7)
            },
        )
        .await;
        assert_eq!(r.unwrap(), 7);
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(
            *rec.seen.lock().unwrap(),
            vec![AuditPhase::Requested, AuditPhase::Applied]
        );
    }

    /// I-A7 route (a): a change the audit log cannot record is not made.
    #[tokio::test]
    async fn a_topology_change_the_audit_log_cannot_record_is_not_proposed() {
        let rec = Arc::new(Phases {
            fail: true,
            ..Phases::default()
        });
        let ran = Arc::new(AtomicBool::new(false));
        let (seen, flag) = (rec.clone(), ran.clone());
        let r = topology_change_audited(
            Some(rec.clone()),
            true,
            "admin",
            action(),
            move || async move {
                let _ = seen;
                flag.store(true, Ordering::SeqCst);
                Ok::<(), std::io::Error>(())
            },
        )
        .await;
        let e = r.expect_err("must refuse");
        assert!(e.to_string().contains("audit log"), "{e}");
        assert!(!ran.load(Ordering::SeqCst), "the change was proposed");
    }

    /// A non-leader neither records nor proposes, and says to forward.
    #[tokio::test]
    async fn a_non_leader_refuses_unrecorded_and_names_the_forward() {
        let rec = Arc::new(Phases::default());
        let ran = Arc::new(AtomicBool::new(false));
        let (seen, flag) = (rec.clone(), ran.clone());
        let r = topology_change_audited(
            Some(rec.clone()),
            false,
            "admin",
            action(),
            move || async move {
                let _ = seen;
                flag.store(true, Ordering::SeqCst);
                Ok::<(), std::io::Error>(())
            },
        )
        .await;
        assert!(r
            .expect_err("must refuse")
            .to_string()
            .contains("forward request to"));
        assert!(!ran.load(Ordering::SeqCst));
        assert!(rec.seen.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod tests {
    use kiseki_common::advisory::{OptOut, WorkloadProfile};
    use kiseki_control::advisory_policy::Amount;
    use kiseki_control::cache_policy::Modes;
    use kiseki_control::operation_records::RecordLimits;

    use super::*;
    use kiseki_audit::store::{AuditLog, AuditQuery};
    use kiseki_common::ids::{CompositionId, NamespaceId};
    use kiseki_control::crypto_boundary::Change as Boundary;
    use kiseki_control::retention::DurableHold;

    /// I-A7: a namespace creation is a topology change in its owner's
    /// trail, so it is in that tenant's export (`A_export`).
    #[test]
    fn a_namespace_creation_is_recorded_in_its_tenants_trail() {
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        let action = ControlAuditAction::CreateNamespace {
            namespace_id: "ns-1".into(),
            tenant,
            shards: 3,
            via: "admin topology route",
            tags: "compliance tags [Hipaa]".into(),
        };
        let (ty, t, d) = describe(&action, &AuditPhase::Requested);
        assert_eq!(ty, AuditEventType::AdminAction);
        assert_eq!(t, Some(tenant));
        assert_eq!(
            d,
            "CreateNamespace ns-1 (3 shards, via admin topology route, compliance tags [Hipaa]): requested"
        );
    }

    /// An org-scoped hold lands in that tenant's trail as a policy change.
    #[tokio::test]
    async fn an_org_hold_is_a_policy_change_in_the_tenant_trail() {
        let audit = Arc::new(AuditLog::new());
        let log = ControlAuditLog::new(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>, 1);
        let org = OrgId(uuid::Uuid::from_u128(7));
        let action = ControlAuditAction::SetRetentionHold {
            hold: DurableHold {
                hold_id: "lit-1".into(),
                scope: DurableHoldScope::Org(org),
                ttl_seconds: 0,
                reason: "case 7".into(),
            },
            tenant: Some(org),
        };
        log.commit("CN=ops-alice", &action, &AuditPhase::Requested)
            .await
            .expect("committed");
        let tenant = audit.query(&AuditQuery {
            tenant_id: Some(org),
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        });
        assert_eq!(tenant.len(), 1, "{tenant:?}");
        assert_eq!(tenant[0].event_type, AuditEventType::PolicyChange);
        assert_eq!(tenant[0].actor, "CN=ops-alice");
        assert!(
            tenant[0]
                .description
                .starts_with("SetRetentionHold lit-1 on org"),
            "{}",
            tenant[0].description
        );
    }

    /// Every phase and scope maps to a policy change with its own text, and
    /// an org hold's release lands in the tenant trail its set did.
    #[test]
    fn each_hold_action_is_described() {
        let org = OrgId(uuid::Uuid::from_u128(7));
        let ns_set = ControlAuditAction::SetRetentionHold {
            hold: DurableHold {
                hold_id: "h".into(),
                scope: DurableHoldScope::Namespace("trials".into()),
                ttl_seconds: 5,
                reason: "r".into(),
            },
            tenant: Some(org),
        };
        assert_eq!(
            describe(&ns_set, &AuditPhase::Requested),
            (
                AuditEventType::PolicyChange,
                Some(org),
                "SetRetentionHold h on a bucket, by its name (ttl 5s, reason \"r\"): requested"
                    .into()
            )
        );
        let id = "00000000-0000-0000-0000-000000000009";
        for (scope, shown) in [
            ("trials", "a bucket, by its name".to_owned()),
            (id, format!("namespace {id}")),
        ] {
            let release = ControlAuditAction::ReleaseRetentionHold {
                hold_id: "h".into(),
                scope: Some(DurableHoldScope::Namespace(scope.into())),
                tenant: None,
            };
            assert_eq!(
                describe(&release, &AuditPhase::Applied).2,
                format!("ReleaseRetentionHold h on {shown}: applied")
            );
        }
        let release = ControlAuditAction::ReleaseRetentionHold {
            hold_id: "h".into(),
            scope: Some(DurableHoldScope::Org(org)),
            tenant: Some(org),
        };
        assert_eq!(
            describe(&release, &AuditPhase::Applied),
            (
                AuditEventType::PolicyChange,
                Some(org),
                audit_text!["ReleaseRetentionHold h on org ", org, ": applied"]
            )
        );
        assert_eq!(
            describe(&release, &AuditPhase::Refused("timeout".into())).2,
            format!(
                "ReleaseRetentionHold h on org {}: failed, outcome unconfirmed: timeout",
                org.0
            )
        );
        let unknown = ControlAuditAction::ReleaseRetentionHold {
            hold_id: "h".into(),
            scope: None,
            tenant: None,
        };
        assert_eq!(
            describe(&unknown, &AuditPhase::Requested),
            (
                AuditEventType::PolicyChange,
                None,
                "ReleaseRetentionHold h: requested".into()
            )
        );
    }

    /// A log that cannot commit refuses, so the action is not taken.
    #[tokio::test]
    async fn a_refused_commit_is_an_error() {
        let log = ControlAuditLog::new(
            Arc::new(kiseki_audit::testing::RefusingAudit) as Arc<dyn AuditOps + Send + Sync>,
            1,
        );
        let action = ControlAuditAction::ReleaseRetentionHold {
            hold_id: "lit-1".into(),
            scope: None,
            tenant: None,
        };
        let err = log
            .commit("x", &action, &AuditPhase::Requested)
            .await
            .expect_err("refused");
        assert_eq!(err.code(), tonic::Code::Unavailable);
    }

    /// I-O6's switch: recorded before the shard changes, or not changed.
    #[tokio::test]
    async fn a_shards_read_only_state_is_recorded_or_refused() {
        use kiseki_log::grpc::MaintenanceRecorder;
        use std::sync::atomic::{AtomicBool, Ordering};
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(9));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let audit = Arc::new(AuditLog::new());
        let stores: [(Arc<dyn AuditOps + Send + Sync>, bool); 2] = [
            (audit.clone(), true),
            (Arc::new(kiseki_audit::testing::RefusingAudit), false),
        ];
        for (store, recorded) in stores {
            let ran = Arc::new(AtomicBool::new(false));
            let flag = ran.clone();
            let r = ShardMaintenanceAudit(Arc::new(ControlAuditLog::new(store, 1)))
                .recorded(
                    None,
                    shard,
                    tenant,
                    true,
                    Box::pin(async move {
                        flag.store(true, Ordering::SeqCst);
                        Ok(())
                    }),
                )
                .await;
            assert_eq!(r.is_ok(), recorded, "{r:?}");
            assert_eq!(ran.load(Ordering::SeqCst), recorded);
        }
        let seen: Vec<_> = audit
            .query(&AuditQuery {
                tenant_id: Some(tenant),
                from: SequenceNumber(0),
                limit: 10,
                event_type: Some(AuditEventType::MaintenanceMode),
            })
            .into_iter()
            .map(|e| e.description)
            .collect();
        let what = format!("SetShardMaintenance {} log read-only=true", shard.0);
        assert_eq!(
            seen,
            [format!("{what}: requested"), format!("{what}: applied")]
        );
    }

    #[test]
    fn what_the_cluster_does_for_itself_is_of_no_tenant() {
        let on = |tenant| ControlAuditAction::SetRecordPipeline { tenant, on: true };
        let whose = |tenant| event_of(&on(tenant), &AuditPhase::Applied).1;
        let one = OrgId(uuid::Uuid::from_u128(7));
        assert_eq!([whose(OrgId::CLUSTER), whose(one)], [None, Some(one)]);
    }

    /// Access to a tenant's data is in that tenant's trail; what concerns
    /// the whole cluster is in the system's.
    #[test]
    #[allow(clippy::too_many_lines)] // one table row per action
    fn each_remaining_action_lands_in_its_trail() {
        let t = OrgId(uuid::Uuid::from_u128(7));
        for (action, kind, tenant, text) in [
            (
                ControlAuditAction::RequestAccess {
                    request_id: "r".into(),
                    tenant: Some(t),
                    scope: "Tenant \"\"".into(),
                },
                AuditEventType::AdminAction,
                Some(t),
                "RequestAccess r to Tenant \"\": applied",
            ),
            (
                ControlAuditAction::AnswerAccess {
                    request_id: "r".into(),
                    tenant: Some(t),
                    requester: "CN=alice".into(),
                    approve: false,
                    reason: String::new(),
                },
                AuditEventType::AdminAction,
                Some(t),
                "DenyAccess r of \"CN=alice\": applied",
            ),
            (
                ControlAuditAction::RegisterPeer {
                    site: "b".into(),
                    endpoint: "e".into(),
                },
                AuditEventType::PolicyChange,
                None,
                "RegisterPeer \"b\" at \"e\": applied",
            ),
            (
                ControlAuditAction::ChangeAccessKey {
                    tenant: t,
                    id: "KS1".into(),
                    revoke: false,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "CreateAccessKey KS1: applied",
            ),
            (
                ControlAuditAction::ChangeAccessKey {
                    tenant: t,
                    id: "KS1".into(),
                    revoke: true,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "RevokeAccessKey KS1: applied",
            ),
            (
                ControlAuditAction::ChangeRights {
                    tenant: t,
                    namespace: Some(NamespaceId(uuid::Uuid::from_u128(8))),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetNamespaceRights on namespace 00000000-0000-0000-0000-000000000008: applied",
            ),
            (
                ControlAuditAction::ChangeRights {
                    tenant: t,
                    namespace: None,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetTenantRights: applied",
            ),
            (
                ControlAuditAction::ChangeOperationRecords {
                    tenant: t,
                    change: RecordsChange::First(false),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetOperationRecords, nothing is done without a record, off: applied",
            ),
            (
                ControlAuditAction::ChangeOperationRecords {
                    tenant: t,
                    change: RecordsChange::Reads(true),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetOperationRecords, reads are recorded, on: applied",
            ),
            (
                ControlAuditAction::ChangeOperationRecords {
                    tenant: t,
                    change: RecordsChange::ReadsIn(NamespaceId(uuid::Uuid::from_u128(8)), true),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetOperationRecords, reads are recorded in namespace \
                 00000000-0000-0000-0000-000000000008, on: applied",
            ),
            (
                ControlAuditAction::ChangeLongestPin {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    longest_ms: Some(0),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetLongestReadPin of namespace \
                 00000000-0000-0000-0000-000000000008, 0 ms: applied",
            ),
            (
                ControlAuditAction::ChangeLongestPin {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    longest_ms: None,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetLongestReadPin of namespace \
                 00000000-0000-0000-0000-000000000008, the default: applied",
            ),
            (
                ControlAuditAction::KeepShards {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    below_pct: Some(7),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "KeepShards of namespace \
                 00000000-0000-0000-0000-000000000008, below 7 per cent: applied",
            ),
            (
                ControlAuditAction::KeepShards {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    below_pct: None,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "KeepShards of namespace \
                 00000000-0000-0000-0000-000000000008, as the cluster: applied",
            ),
            (
                ControlAuditAction::ChangeShardBounds {
                    tenant: t,
                    bounds: Some(kiseki_control::first_shards::Bounds { min: 1, max: 8 }),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetShardBounds, min=1, max=8: applied",
            ),
            (
                ControlAuditAction::ChangeShardBounds {
                    tenant: t,
                    bounds: None,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetShardBounds, none: applied",
            ),
            (
                ControlAuditAction::ChangeQuota {
                    whose: Whose::Ceiling(t),
                    before: Limits::default(),
                    after: Limits {
                        capacity: 7,
                        ..Limits::default()
                    },
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetQuota, the ceiling, from 0 bytes, 0 data and 0 metadata operations a second \
                 to 7 bytes, 0 data and 0 metadata operations a second (0: no limit): applied",
            ),
            (
                ControlAuditAction::ChangeCompression {
                    tenant: t,
                    on: true,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetCompression, on: applied",
            ),
            (
                ControlAuditAction::ChangeCompression {
                    tenant: t,
                    on: false,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetCompression, off: applied",
            ),
            (
                ControlAuditAction::ChangeCryptoBoundary {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    change: Boundary::BestEffort(true),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetCryptoBoundary, bucket 00000000-0000-0000-0000-000000000008, \
                 crypto_shred_policy to best_effort: applied",
            ),
            (
                ControlAuditAction::ChangeCryptoBoundary {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    change: Boundary::Trusted(true),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetCryptoBoundary, bucket 00000000-0000-0000-0000-000000000008, \
                 crypto_boundary to TrustedCompute: applied",
            ),
            (
                ControlAuditAction::ChangeCachePolicy {
                    tenant: Some(t),
                    change: vec![
                        Setting::Enabled(Some(false)),
                        Setting::Modes(Some(Modes {
                            pinned: true,
                            organic: true,
                            bypass: false,
                        })),
                        Setting::MaxBytes(Some(5)),
                    ],
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetCachePolicy of the tenant, the cache off, modes pinned organic, \
                 at most 5 bytes for a mount: applied",
            ),
            (
                ControlAuditAction::RecordKeyShare {
                    tenant: t,
                    proposal: uuid::Uuid::from_u128(7),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "RecordKeyShare of the proposal 00000000-0000-0000-0000-000000000007: applied",
            ),
            (
                ControlAuditAction::ChangeCachePolicy {
                    tenant: None,
                    change: vec![
                        Setting::TtlMs(Some(7)),
                        Setting::Staging(None),
                        Setting::Modes(None),
                        Setting::MaxBytes(None),
                    ],
                },
                AuditEventType::PolicyChange,
                None,
                "SetCachePolicy of the cluster, metadata for 7 ms, staging the default, \
                 modes the default, at most the default: applied",
            ),
            (
                ControlAuditAction::ChangeAdvisoryPolicy {
                    tenant: Some(t),
                    change: Change::State(OptOut::Draining),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetAdvisoryState of the tenant, draining: applied",
            ),
            (
                ControlAuditAction::ChangeAdvisoryPolicy {
                    tenant: None,
                    change: Change::Amounts(vec![
                        (Amount::HintsPerSec, Some(5)),
                        (Amount::PrefetchBytesPerSec, None),
                    ]),
                },
                AuditEventType::PolicyChange,
                None,
                "SetAdvisoryLimits of the cluster, hints 5, prefetch-bytes the default: applied",
            ),
            (
                ControlAuditAction::ChangeAdvisoryPolicy {
                    tenant: Some(t),
                    change: Change::Bounds(vec![
                        Bound::Priority(Some(Priority::Batch)),
                        Bound::Profiles(Some(
                            [WorkloadProfile::BatchEtl, WorkloadProfile::AiTraining]
                                .into_iter()
                                .collect(),
                        )),
                    ]),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetAdvisoryBounds of the tenant, highest priority batch, profiles ai-training batch-etl: applied",
            ),
            (
                ControlAuditAction::ChangeAdvisoryPolicy {
                    tenant: None,
                    change: Change::Bounds(vec![Bound::Priority(None), Bound::Profiles(None)]),
                },
                AuditEventType::PolicyChange,
                None,
                "SetAdvisoryBounds of the cluster, highest priority the default, profiles the default: applied",
            ),
            (
                ControlAuditAction::ChangeRecordLimits(RecordLimits {
                    node: Some(kiseki_common::ids::NodeId(3)),
                    kept_ms: Some(86_400_000),
                    share_ppm: None,
                    events_kept_ms: None,
                }),
                AuditEventType::PolicyChange,
                None,
                "SetRecordLimits of node 3, kept for 86400000 ms: applied",
            ),
            (
                ControlAuditAction::ChangeRecordLimits(RecordLimits {
                    node: None,
                    kept_ms: None,
                    share_ppm: Some(1000),
                    events_kept_ms: None,
                }),
                AuditEventType::PolicyChange,
                None,
                "SetRecordLimits of the cluster, 1000 millionths of a node: applied",
            ),
            (
                ControlAuditAction::ChangeRecordLimits(RecordLimits {
                    events_kept_ms: Some(5),
                    ..RecordLimits::default()
                }),
                AuditEventType::PolicyChange,
                None,
                "SetRecordLimits of the cluster, events kept for 5 ms: applied",
            ),
            (
                ControlAuditAction::HoldRecords {
                    tenant: t,
                    by: RecordHolder::Tenant,
                    on: true,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetRecordHold, the tenant's, on: applied",
            ),
            (
                ControlAuditAction::HoldRecords {
                    tenant: t,
                    by: RecordHolder::Cluster,
                    on: false,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetRecordHold, the cluster's, off: applied",
            ),
            (
                ControlAuditAction::SetRecordPipeline {
                    tenant: t,
                    on: false,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "SetRecordPipeline, off: applied",
            ),
            (
                ControlAuditAction::GiveUpRecords {
                    tenant: t,
                    node: NodeId(3),
                    segment: uuid::Uuid::nil(),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "GiveUpRecords, segment 00000000-0000-0000-0000-000000000000 of node 3: applied",
            ),
            (
                ControlAuditAction::ChangePolicy {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    remove: false,
                    by: None,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "bucket policy of namespace 00000000-0000-0000-0000-000000000008 set: applied",
            ),
            (
                ControlAuditAction::ChangePolicy {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    remove: true,
                    by: Some("c2VhbGVk".into()),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "bucket policy of namespace 00000000-0000-0000-0000-000000000008 removed by \
                 c2VhbGVk: applied",
            ),
            (
                ControlAuditAction::ChangeFileRights {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    file: kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(9)),
                    what: FileRightsChange::Mode,
                    by: "c2VhbGVk".into(),
                },
                AuditEventType::PolicyChange,
                Some(t),
                "mode of file 00000000-0000-0000-0000-000000000009 in namespace \
                 00000000-0000-0000-0000-000000000008 changed by c2VhbGVk: applied",
            ),
            (
                ControlAuditAction::GiveSessionKey {
                    tenant: t,
                    id: "KT1".into(),
                    provider: "https://idp.example".into(),
                    signing_key: "k1".into(),
                },
                AuditEventType::AuthSuccess,
                Some(t),
                "S3 session key KT1, vouched for by https://idp.example with the signing key k1: \
                 applied",
            ),
            (
                ControlAuditAction::GiveNfsPass {
                    tenant: t,
                    id: "KN1".into(),
                    provider: "https://idp.example".into(),
                    signing_key: "k1".into(),
                },
                AuditEventType::AuthSuccess,
                Some(t),
                "NFS pass KN1, vouched for by https://idp.example with the signing key k1: \
                 applied",
            ),
            (
                ControlAuditAction::UseTicket {
                    tenant: t,
                    id: "0a1b".into(),
                    provider: "https://idp.example".into(),
                    service_key: 7,
                },
                AuditEventType::AuthSuccess,
                Some(t),
                "Kerberos ticket 0a1b of the realm of https://idp.example, opened with the \
                 service key 7: applied",
            ),
            (
                ControlAuditAction::ChangeProviders {
                    tenant: t,
                    what: ProviderChange::Keytab,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "ChangeIdentityProviders, a keytab entered: applied",
            ),
            (
                ControlAuditAction::ChangeProviders {
                    tenant: t,
                    what: ProviderChange::TakeAwayServiceKeys,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "ChangeIdentityProviders, Kerberos keys taken away: applied",
            ),
            (
                ControlAuditAction::ChangeProviders {
                    tenant: t,
                    what: ProviderChange::Enter,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "ChangeIdentityProviders, one entered or changed: applied",
            ),
            (
                ControlAuditAction::ChangeProviders {
                    tenant: t,
                    what: ProviderChange::EndSessions,
                },
                AuditEventType::PolicyChange,
                Some(t),
                "ChangeIdentityProviders, sessions ended: applied",
            ),
            (
                ControlAuditAction::ChangeUnnamedObject {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    object: CompositionId(uuid::Uuid::from_u128(9)),
                    remove: false,
                },
                AuditEventType::AdminAction,
                Some(t),
                "NameUnnamedObject 00000000-0000-0000-0000-000000000009 in namespace \
                 00000000-0000-0000-0000-000000000008: applied",
            ),
            (
                ControlAuditAction::ChangeUnnamedObject {
                    tenant: t,
                    namespace: NamespaceId(uuid::Uuid::from_u128(8)),
                    object: CompositionId(uuid::Uuid::from_u128(9)),
                    remove: true,
                },
                AuditEventType::AdminAction,
                Some(t),
                "RemoveUnnamedObject 00000000-0000-0000-0000-000000000009 in namespace \
                 00000000-0000-0000-0000-000000000008: applied",
            ),
            (
                ControlAuditAction::SetMaintenanceMode { enabled: true },
                AuditEventType::MaintenanceMode,
                None,
                "SetMaintenanceMode enabled=true: applied",
            ),
            (
                ControlAuditAction::CreateTenancy {
                    tenant: t,
                    policy: "none".into(),
                },
                AuditEventType::PolicyChange,
                Some(t),
                &format!("CreateOrganization {} (none): applied", t.0),
            ),
            (
                ControlAuditAction::ReadNamespaces {
                    tenant: t,
                    request_id: "r".into(),
                },
                AuditEventType::AdminAction,
                Some(t),
                "ListNamespaces under access request r: applied",
            ),
        ] {
            assert_eq!(
                describe(&action, &AuditPhase::Applied),
                (kind, tenant, AuditText::of_record(text.to_owned()))
            );
        }
    }
}
