//! The two calls of ADR-047 R3-13, and what the drain driver asks before it
//! forces a node out of a shard.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use kiseki_audit::{audit_text, AuditOps, AuditText, Named, Reported, Typed};
use kiseki_common::ids::{NodeId, OrgId, ShardId};
use kiseki_control::control_audit::{audited, ControlAuditAction, ControlAuditRecorder};
use kiseki_control::iam::wall_clock_ms;
use kiseki_log::raft_shard_store::{Approval, Away, NotForced, RaftShardStore};
use kiseki_log::round::Missing;
use kiseki_proto::v1 as pb;
use tonic::Status;
use uuid::Uuid;

use super::super::hold_registry::ControlRaftRegistry;
use super::super::{ControlCommand, OpenRaftControlStore};
use super::{ForcedRemoval, ForcedRequest, Shown, MAX_REASON};

/// How long the leader waits to have applied what is committed.
const CATCH_UP: Duration = Duration::from_secs(5);

/// How long one node may take to tell what its shards lack: it asks their voters, and
/// some of them are dead.
const ASK_LIMIT: Duration = Duration::from_secs(15);

/// How many shards a node looks at beside each other.
const AT_ONCE: usize = 32;

/// What the leader of a shard says about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Led {
    pub(crate) shard: Uuid,
    pub(crate) term: u64,
    /// `None`: the node does not vote in it.
    pub(crate) lacks: Option<Shown>,
    pub(crate) goes_on: bool,
}

/// What the shards that have the node lack beside it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Found {
    /// Those that it has to be forced out of.
    shards: BTreeMap<Uuid, Shown>,
    /// Those that nobody leads, whose leader does not answer, or has no majority without it.
    beyond_help: BTreeSet<Uuid>,
}

/// Put together what the nodes said. `listed` are the shards that the asking node knows
/// to have the voter: for those, no answer is an answer.
fn found(listed: BTreeSet<Uuid>, said: impl IntoIterator<Item = Led>) -> Found {
    let mut led: BTreeMap<Uuid, Led> = BTreeMap::new();
    for one in said {
        // Two can say that they lead a shard: one of them does not know yet.
        if led.get(&one.shard).is_none_or(|l| l.term < one.term) {
            led.insert(one.shard, one);
        }
    }
    let mut found = Found {
        beyond_help: listed
            .into_iter()
            .filter(|s| !led.contains_key(s))
            .collect(),
        ..Found::default()
    };
    for (shard, one) in led {
        match one.lacks {
            Some(_) if !one.goes_on => {
                found.beyond_help.insert(shard);
            }
            Some(lacks) if lacks != Shown::default() => {
                found.shards.insert(shard, lacks);
            }
            // It can go without a loss, or it has gone.
            _ => {}
        }
    }
    found
}

/// Whether a request that shows `shown` covers what is `now` missing.
fn covers(shown: &BTreeMap<Uuid, Shown>, now: &BTreeMap<Uuid, Shown>) -> bool {
    now.iter().all(|(shard, lacks)| {
        let shown = shown.get(shard);
        shown.is_some_and(|shown| missing(lacks).is_within(&missing(shown)))
    })
}

fn missing(shown: &Shown) -> Missing {
    Missing {
        unsure: shown.unsure.clone(),
        silent: shown.silent.clone(),
    }
}

/// Which shards have a voter, and what they lack beside it.
#[tonic::async_trait]
pub(crate) trait Shards: Send + Sync {
    /// The shards that have voter `node`, as far as this node knows.
    fn listing(&self, node: u64) -> BTreeSet<Uuid>;
    /// What every node that answers says about the shards it leads.
    async fn lacking(&self, node: u64) -> Vec<Led>;
}

/// The shards of the cluster.
pub(crate) struct ClusterShards {
    pub(crate) here: Arc<RaftShardStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
}

impl ClusterShards {
    /// The answer of this node.
    pub(crate) async fn led_here(&self, node: u64) -> Vec<Led> {
        let away = &Away::default();
        let looked = self.here.shard_ids().into_iter().map(|shard| async move {
            let view = self.here.membership_view(shard)?;
            if view.leader != Some(view.local) {
                return None;
            }
            // `Err`: it does not lead any more, or is between two memberships.
            let beside = self.here.missing_beside(shard, node, away).await.ok()?;
            let votes = view.voters.contains(&node);
            Some(Led {
                shard: shard.0,
                term: beside.term,
                lacks: votes.then_some(Shown {
                    unsure: beside.missing.unsure,
                    silent: beside.missing.silent,
                }),
                goes_on: beside.goes_on,
            })
        });
        let looked = futures::stream::iter(looked).buffer_unordered(AT_ONCE);
        looked.filter_map(std::future::ready).collect().await
    }
}

#[tonic::async_trait]
impl Shards for ClusterShards {
    fn listing(&self, node: u64) -> BTreeSet<Uuid> {
        let views = self.here.shard_ids().into_iter();
        let views = views.filter_map(|s| Some((s, self.here.membership_view(s)?)));
        let listing = views.filter(|(_, view)| view.voters.contains(&node));
        listing.map(|(shard, _)| shard.0).collect()
    }

    async fn lacking(&self, node: u64) -> Vec<Led> {
        let others = self.registry.other_nodes().map(|peer| async move {
            let asked = tokio::time::timeout(ASK_LIMIT, self.registry.missing_voters(peer, node));
            match asked.await {
                Ok(Ok(answer)) => answer.shards.into_iter().filter_map(heard).collect(),
                Ok(Err(e)) => {
                    tracing::info!(peer, error = %e.message(), "forced removal: a node does not answer");
                    Vec::new()
                }
                Err(_) => {
                    tracing::info!(peer, "forced removal: a node takes too long to answer");
                    Vec::new()
                }
            }
        });
        let others = futures::future::join_all(others);
        let (here, others) = tokio::join!(self.led_here(node), others);
        here.into_iter()
            .chain(others.into_iter().flatten())
            .collect()
    }
}

fn heard(led: pb::LedShard) -> Option<Led> {
    let lacks = led.lacks?;
    Some(Led {
        shard: Uuid::parse_str(&lacks.shard_id).ok()?,
        term: led.term,
        lacks: led.votes.then(|| Shown {
            unsure: lacks.unsure.into_iter().collect(),
            silent: lacks.silent.into_iter().collect(),
        }),
        goes_on: led.goes_on,
    })
}

pub(crate) fn said(led: Led) -> pb::LedShard {
    pb::LedShard {
        votes: led.lacks.is_some(),
        lacks: Some(lack(led.shard, &led.lacks.unwrap_or_default())),
        term: led.term,
        goes_on: led.goes_on,
    }
}

fn lack(shard: Uuid, shown: &Shown) -> pb::ShardLack {
    pb::ShardLack {
        shard_id: shard.to_string(),
        unsure: shown.unsure.iter().copied().collect(),
        silent: shown.silent.iter().copied().collect(),
    }
}

/// A request as an admin sees it.
fn told(removal: &ForcedRemoval) -> pb::ForcedRemovalInfo {
    let asked = &removal.request;
    let yes = removal.approved.as_ref();
    pb::ForcedRemovalInfo {
        number: removal.number,
        node_id: asked.node.0,
        reason: asked.reason.clone(),
        proposed_by: asked.proposer.clone(),
        proposed_ms: asked.at_ms,
        approved_by: yes.map(|a| a.admin.clone()).unwrap_or_default(),
        approved_ms: yes.map_or(0, |a| a.at_ms),
        shards: asked.shards.iter().map(|(s, l)| lack(*s, l)).collect(),
        beyond_help: asked.beyond_help.iter().map(Uuid::to_string).collect(),
        until_ms: removal.until_ms(),
    }
}

/// Takes the requests, at the leader of the control plane.
pub(crate) struct ForcedAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) shards: Arc<dyn Shards>,
    pub(crate) recorder: Arc<dyn ControlAuditRecorder>,
}

impl ForcedAdmin {
    /// This node leads the control plane, and has applied what is committed.
    async fn at_leader(&self) -> Result<(), Status> {
        self.registry.leads().await?;
        let there = self.control.catch_up(CATCH_UP).await;
        there.map_err(|e| Status::unavailable(e.to_string()))
    }

    /// What the shards lack without `node`.
    async fn look(&self, node: u64) -> Found {
        let said = self.shards.lacking(node).await;
        found(self.shards.listing(node), said)
    }

    /// Cluster admin `who` asks to force `node` out.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads, the node does not drain, or no shard can
    /// be helped by it; `UNAVAILABLE`.
    pub(crate) async fn propose(
        &self,
        who: String,
        ask: pb::ProposeForcedRemovalRequest,
    ) -> Result<pb::ForcedRemovalInfo, Status> {
        self.at_leader().await?;
        let reason = ask.reason.trim().to_owned();
        if reason.is_empty()
            || reason.chars().count() > MAX_REASON
            || reason.chars().any(char::is_control)
        {
            return Err(Status::invalid_argument(format!(
                "it needs a reason, in one line of up to {MAX_REASON} characters"
            )));
        }
        let node = NodeId(ask.node_id);
        if !self.control.state().draining_nodes().await.contains(&node) {
            return Err(Status::failed_precondition(format!(
                "node {} does not drain: drain it first",
                node.0
            )));
        }
        let Found {
            shards,
            beyond_help,
        } = self.look(node.0).await;
        if shards.is_empty() {
            return Err(Status::failed_precondition(match beyond_help.len() {
                0 => format!(
                    "no shard needs it: node {} can leave all of them without a loss",
                    node.0
                ),
                n => format!(
                    "no shard can be helped by it: {n} have no majority without node {}, \
                     nobody leads them now, or their leader does not answer",
                    node.0
                ),
            }));
        }
        let action = ControlAuditAction::ProposeForcedRemoval {
            node,
            reason: reason.clone(),
            shards: shards.len(),
        };
        let request = ForcedRequest {
            node,
            reason,
            proposer: who.clone(),
            at_ms: wall_clock_ms(),
            shards,
            beyond_help,
        };
        let cmd = ControlCommand::ProposeForcedRemoval { request };
        self.submit("ProposeForcedRemoval", who, action, cmd)
            .await?;
        let made = self.control.state().forced_removals().await;
        let made = made.iter().find(|r| r.request.node == node);
        made.map(told)
            .ok_or_else(|| Status::aborted("the request has ended already"))
    }

    /// Cluster admin `who` answers request `number`.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads, there is no such request, it is the
    /// proposer who approves, or more is missing than was shown; `UNAVAILABLE`.
    pub(crate) async fn answer(
        &self,
        who: String,
        ask: pb::AnswerForcedRemovalRequest,
    ) -> Result<(), Status> {
        self.at_leader().await?;
        let (number, approve) = (ask.number, ask.approve);
        let all = self.control.state().forced_removals().await;
        let removal = all.iter().find(|r| r.number == number);
        let request = &removal
            .ok_or_else(|| Status::failed_precondition("there is no such request"))?
            .request;
        if approve {
            let now = self.look(request.node.0).await;
            if !covers(&request.shards, &now.shards) {
                return Err(Status::failed_precondition(
                    "more voters are missing than the request shows: refuse it and \
                     propose it anew",
                ));
            }
        }
        let action = ControlAuditAction::AnswerForcedRemoval {
            number,
            node: request.node,
            approve,
        };
        let cmd = ControlCommand::AnswerForcedRemoval {
            number,
            admin: who.clone(),
            approve,
            at_ms: wall_clock_ms(),
        };
        self.submit("AnswerForcedRemoval", who, action, cmd).await
    }

    async fn submit(
        &self,
        op: &'static str,
        who: String,
        action: ControlAuditAction,
        cmd: ControlCommand,
    ) -> Result<(), Status> {
        let registry = Arc::clone(&self.registry);
        audited(
            Arc::clone(&self.recorder),
            who,
            action,
            move || async move { registry.at_leader(op, cmd).await },
        )
        .await
    }

    /// The requests that are not over.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION` if another node leads; `UNAVAILABLE`.
    pub(crate) async fn list(&self) -> Result<Vec<pb::ForcedRemovalInfo>, Status> {
        self.at_leader().await?;
        let (all, now) = (
            self.control.state().forced_removals().await,
            wall_clock_ms(),
        );
        Ok(all.iter().filter(|r| r.holds_at(now)).map(told).collect())
    }

    /// Whether request `number` is approved and holds now, by this node's clock.
    ///
    /// # Errors
    /// This node does not lead, or cannot tell.
    pub(crate) async fn holds(&self, number: u64) -> Result<bool, Status> {
        self.at_leader().await?;
        let (all, now) = (
            self.control.state().forced_removals().await,
            wall_clock_ms(),
        );
        Ok(all
            .iter()
            .any(|r| r.number == number && r.approved.is_some() && r.holds_at(now)))
    }
}

/// The two admins' word for one shard (R3-13), as the node that leads it knows it.
pub(crate) struct Word {
    registry: Arc<ControlRaftRegistry>,
    admin: Arc<ForcedAdmin>,
    audit: Arc<dyn AuditOps + Send + Sync>,
    /// This node.
    recorder: u64,
    removal: ForcedRemoval,
    shard: ShardId,
    /// Whose shard it is: the record is in the tenant's trail.
    tenant: Option<OrgId>,
    /// Whether the audit log has it that the removal began.
    begun: AtomicBool,
}

impl Word {
    pub(crate) fn new(
        registry: Arc<ControlRaftRegistry>,
        admin: Arc<ForcedAdmin>,
        audit: Arc<dyn AuditOps + Send + Sync>,
        recorder: u64,
        removal: ForcedRemoval,
        shard: ShardId,
        tenant: Option<OrgId>,
    ) -> Self {
        Self {
            registry,
            admin,
            audit,
            recorder,
            removal,
            shard,
            tenant,
            begun: AtomicBool::new(false),
        }
    }

    /// Record how a removal ended, if it had begun or the voter is out.
    pub(crate) async fn ended(&self, how: &Result<(), NotForced>) {
        let begun = self.begun.load(Ordering::Acquire);
        let (full, plain): (AuditText, &'static str) = match how {
            Ok(()) if begun => ("applied".into(), "applied"),
            Ok(()) => ("applied, without a loss".into(), "applied, without a loss"),
            Err(_) if !begun => return,
            Err(e @ NotForced::HalfDone(_)) => (
                audit_text!["not finished: ", Reported(e)],
                "not finished; acknowledged writes may be lost",
            ),
            Err(e) => (
                audit_text!["ended, and nothing was given up: ", Reported(e)],
                "ended, and nothing was given up",
            ),
        };
        self.record(full, plain).await;
    }

    /// Which voters the admins were shown for this shard.
    pub(crate) fn shown(&self) -> Option<Missing> {
        self.removal.request.shards.get(&self.shard.0).map(missing)
    }

    /// Record what is done about the shard: in the cluster's trail in full, for its admins,
    /// and in the trail of the tenant whose shard it is without the admins and their
    /// words, which may be about others.
    async fn record(&self, full: AuditText, plain: &'static str) -> bool {
        let request = &self.removal.request;
        let yes = self.removal.approved.as_ref();
        let whole = audit_text![
            "shard ",
            self.shard,
            ": voter ",
            request.node,
            " forced out (request ",
            self.removal.number,
            ", proposed by ",
            Named(&request.proposer),
            ", approved by ",
            Named(yes.map_or("nobody", |a| &a.admin)),
            ", reason ",
            Typed(&request.reason),
            "): ",
            full
        ];
        let tenants = audit_text![
            "shard ",
            self.shard,
            ": the cluster's admins force a dead node out, which can lose acknowledged writes: ",
            plain
        ];
        let tenants = self.tenant.map(|tenant| (Some(tenant), tenants));
        for (tenant, line) in [(None, whole)].into_iter().chain(tenants) {
            let mut event =
                crate::drain_driver::node_lifecycle_event(self.recorder, "control-plane", line);
            event.tenant_id = tenant;
            if let Err(e) = self.audit.append_committed(event).await {
                tracing::warn!(shard_id = %self.shard.0, error = %e, "forced removal: audit log refused the record");
                return false;
            }
        }
        true
    }
}

#[tonic::async_trait]
impl Approval for Word {
    async fn begins(&self, missing: &Missing) -> bool {
        let nodes = |nodes: &BTreeSet<u64>| format!("{nodes:?}");
        let what = audit_text![
            "requested; voters that may have lost writes: ",
            Reported(nodes(&missing.unsure)),
            ", that do not answer: ",
            Reported(nodes(&missing.silent))
        ];
        let begins = self.holds().await && self.record(what, "requested").await;
        self.begun.store(begins, Ordering::Release);
        begins
    }

    async fn holds(&self) -> bool {
        let number = self.removal.number;
        let told = match self.registry.leads().await {
            Ok(()) => self.admin.holds(number).await,
            Err(_) => self.registry.forced_removal_holds(number).await,
        };
        told.unwrap_or_else(|e| {
            tracing::info!(shard_id = %self.shard.0, error = %e.message(), "forced removal: the approval is not confirmed");
            false
        })
    }
}

#[cfg(test)]
mod tests;
