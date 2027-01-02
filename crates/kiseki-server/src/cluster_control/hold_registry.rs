//! D28e: `ControlService`'s retention holds, recorded in the control-plane
//! Raft (ADR-051 rev 2, Alternative C). I-T4: its access requests and their
//! answers, too, so an approval holds on every node.
//!
//! A hold is acknowledged only once every voter has matched its entry
//! (`submit_and_wait_for_voters`), so an acknowledged hold is in every
//! node's state before any node is told it holds. Each node's reclaim
//! fence reads that state (`ControlStateMachine::with_reclaim_fence`).

use std::sync::Arc;

use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{NodeId, OrgId};
use kiseki_control::iam::{wall_clock_ms, AccessRequest, AccessRequestRegistry};
use kiseki_control::retention::{DurableHold, DurableHoldScope, KnownHold, RetentionHoldRegistry};
use tonic::Status;

use super::commands::{RetentionHoldRecord, RetentionHoldScope};
use super::current::CATCH_UP_WAIT;
use super::key_counts::Counted;
use super::state_machine::namespace_uuid;
use super::{ControlCommand, OpenRaftControlStore};

/// How long a hold waits for every voter to match it.
const VOTER_WAIT: std::time::Duration = crate::storage_admin::CONTROL_VOTER_WAIT;

/// [`RetentionHoldRegistry`] and [`AccessRequestRegistry`] over this node's
/// control-plane Raft.
pub struct ControlRaftRegistry {
    store: Arc<OpenRaftControlStore>,
    self_node_id: u64,
    /// Who there is to ask, and where the leader is.
    nodes: ClusterNodes,
    peer_tls: Option<tonic::transport::ClientTlsConfig>,
}

impl ControlRaftRegistry {
    /// This node.
    pub(super) const fn node(&self) -> u64 {
        self.self_node_id
    }

    /// Record through `store`; `self_node_id` is this node.
    #[must_use]
    pub fn new(store: Arc<OpenRaftControlStore>, self_node_id: u64) -> Self {
        Self {
            store,
            self_node_id,
            nodes: ClusterNodes::default(),
            peer_tls: None,
        }
    }

    /// Forward from a follower to the control-plane leader through its
    /// `SubmitControlCommand` (ADR-025, 2026-12-15 amendment), asking it
    /// to answer only once every voter has the hold. Without this a
    /// follower refuses and names the leader.
    #[must_use]
    pub fn with_forwarding(
        mut self,
        nodes: ClusterNodes,
        peer_tls: Option<tonic::transport::ClientTlsConfig>,
    ) -> Self {
        self.nodes = nodes;
        self.peer_tls = peer_tls;
        self
    }

    async fn forward(
        &self,
        op: &str,
        leader: u64,
        cmd: &ControlCommand,
        reach: Reach,
    ) -> Result<(), Status> {
        let Some(addr) = self.addr_of(leader) else {
            return Err(Status::unavailable(format!(
                "{op}: this node is not the control-plane leader; retry on node-{leader}"
            )));
        };
        let command_json = serde_json::to_vec(cmd)
            .map_err(|e| Status::internal(format!("{op}: encode control command: {e}")))?;
        let mut client =
            crate::storage_admin::open_admin_channel(&addr, self.peer_tls.as_ref()).await?;
        client
            .submit_control_command(kiseki_proto::v1::SubmitControlCommandRequest {
                command_json,
                wait_for_voters: matches!(reach, Reach::EveryVoter),
            })
            .await
            .map(|_| ())
            .map_err(|s| match reach {
                _ if s.code() == tonic::Code::AlreadyExists => s,
                // Apply refused it on every replica: a definite answer.
                Reach::Majority if s.code() == tonic::Code::FailedPrecondition => s,
                _ => unconfirmed(
                    op,
                    &format!("forwarded to node-{leader}: {}", s.message()),
                    reach,
                ),
            })
    }

    /// I-A7: a gateway's first touch of a namespace. A majority is enough:
    /// a node that lags confirms an unknown namespace with the control plane
    /// before it answers a read (I-CS2), and one that is down must not stop
    /// every other node from creating buckets.
    ///
    /// # Errors
    /// `ALREADY_EXISTS` if somebody created it before; `UNAVAILABLE` if it is
    /// not confirmed.
    pub(crate) async fn create_namespace(&self, cmd: ControlCommand) -> Result<(), Status> {
        self.submit("CreateNamespace", cmd, Reach::Majority).await
    }

    /// I-L17: a step of a split, from the leader of the shard that is split.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION` if the control plane refuses it; `UNAVAILABLE` if
    /// it is not confirmed.
    pub(crate) async fn split(&self, cmd: ControlCommand) -> Result<(), Status> {
        self.submit("Split", cmd, Reach::Majority).await
    }

    /// Whether this node leads the control plane.
    ///
    /// # Errors
    /// `NOT_LEADER` if another node does; `UNAVAILABLE` if nobody does.
    pub(crate) async fn leads(&self) -> Result<(), Status> {
        match self.store.raft().current_leader().await {
            Some(leader) if leader == self.self_node_id => Ok(()),
            Some(_) => Err(Status::failed_precondition(
                kiseki_control::access_keys::NOT_LEADER,
            )),
            None => Err(Status::unavailable("no control-plane leader; try again")),
        }
    }

    /// ADR-059 D2: has the leader fetch what the providers of `tenant` publish.
    ///
    /// # Errors
    /// `UNAVAILABLE` if there is no leader, or it cannot tell now.
    pub(crate) async fn refresh_provider_keys(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<(), Status> {
        let ask = kiseki_proto::v1::RefreshProviderKeysRequest {
            tenant_id: tenant.0.to_string(),
        };
        let mut leader = self.leader().await?;
        leader.refresh_provider_keys(ask).await.map(drop)
    }

    /// ADR-059 D9: has the leader change a bucket's policy for a client of this node.
    ///
    /// # Errors
    /// The leader's. `UNAVAILABLE` if there is none.
    pub(crate) async fn change_policy_for(
        &self,
        ask: kiseki_proto::v1::ChangePolicyForRequest,
    ) -> Result<kiseki_proto::v1::ChangePolicyForResponse, Status> {
        let mut leader = self.leader().await?;
        let answer = leader.change_policy_for(ask).await;
        answer.map(tonic::Response::into_inner)
    }

    /// The nodes beside this one.
    pub(crate) fn other_nodes(&self) -> impl Iterator<Item = u64> {
        let mut ids = self.nodes.who_can_have().ids().to_vec();
        ids.retain(|id| *id != self.self_node_id);
        ids.into_iter()
    }

    /// Where `node` answers what nodes ask each other.
    fn addr_of(&self, node: u64) -> Option<String> {
        self.nodes.who_can_have().get(node)?.admin.clone()
    }

    /// A connection to `peer`, for what nodes ask each other.
    ///
    /// # Errors
    /// `UNAVAILABLE` if there is none.
    pub(crate) async fn connect(
        &self,
        peer: u64,
    ) -> Result<crate::storage_admin::AdminClient, Status> {
        let addr = self.addr_of(peer);
        let addr = addr.ok_or_else(|| Status::unavailable("no address"))?;
        crate::storage_admin::open_admin_channel(&addr, self.peer_tls.as_ref()).await
    }

    /// ADR-047 R3-13: what the shards that `peer` leads lack beside `node`.
    ///
    /// # Errors
    /// `UNAVAILABLE` if the peer does not answer; its refusal.
    pub(crate) async fn missing_voters(
        &self,
        peer: u64,
        node: u64,
    ) -> Result<kiseki_proto::v1::MissingVotersResponse, Status> {
        let mut peer = self.connect(peer).await?;
        let ask = kiseki_proto::v1::MissingVotersRequest { node_id: node };
        let answer = peer.missing_voters(ask).await;
        answer.map(tonic::Response::into_inner)
    }

    /// ADR-047 R3-13: whether request `number` holds, by the leader's clock.
    ///
    /// # Errors
    /// `UNAVAILABLE` if there is no leader, or it cannot tell.
    pub(crate) async fn forced_removal_holds(&self, number: u64) -> Result<bool, Status> {
        let mut leader = self.leader().await?;
        let ask = kiseki_proto::v1::ForcedRemovalHoldsRequest { number };
        let answer = leader.forced_removal_holds(ask).await?;
        Ok(answer.into_inner().holds)
    }

    async fn leader(&self) -> Result<crate::storage_admin::AdminClient, Status> {
        let leader = self.store.raft().current_leader().await;
        let addr = leader.and_then(|leader| self.addr_of(leader));
        let addr = addr.ok_or_else(|| Status::unavailable("no control-plane leader"))?;
        crate::storage_admin::open_admin_channel(&addr, self.peer_tls.as_ref()).await
    }

    /// This node's copy.
    pub(crate) fn state(&self) -> super::ControlStateMachine {
        self.store.state()
    }

    /// Commit `cmd` if this node leads the control plane. It is not one that
    /// a node may forward for another.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION` naming the leader; `UNAVAILABLE` if there is none
    /// or the commit is not confirmed.
    pub(crate) async fn at_leader(&self, op: &str, cmd: ControlCommand) -> Result<(), Status> {
        match self.store.raft().current_leader().await {
            Some(leader) if leader != self.self_node_id => Err(Status::failed_precondition(
                format!("{op}: ask node {leader}, which leads the control plane"),
            )),
            _ => self.submit(op, cmd, Reach::Majority).await,
        }
    }

    /// Says what this node has under system keys that are being retired (ADR-003 Rev 3).
    ///
    /// # Errors
    /// There is no leader, or it did not take the count.
    pub(crate) async fn record_key_count(&self, counted: Counted) -> Result<(), Status> {
        let node = NodeId(self.self_node_id);
        let cmd = ControlCommand::RecordKeyCount {
            node,
            counted,
            at_ms: 0,
        };
        // For the leader's own. It stamps those of the others again.
        let cmd = cmd.stamped_by_leader(wall_clock_ms());
        let cmd = cmd.map_err(Status::failed_precondition)?;
        self.submit("RecordKeyCount", cmd, Reach::Majority).await
    }

    async fn submit(&self, op: &str, cmd: ControlCommand, reach: Reach) -> Result<(), Status> {
        match self.store.raft().current_leader().await {
            Some(l) if l == self.self_node_id => {}
            Some(l) => return self.forward(op, l, &cmd, reach).await,
            None => {
                return Err(Status::unavailable(format!(
                    "{op}: no control-plane leader; retry"
                )))
            }
        }
        let submitted = match reach {
            Reach::EveryVoter => self.store.submit_and_wait_for_voters(cmd, VOTER_WAIT).await,
            Reach::Majority => self.store.submit(cmd).await,
        };
        let response = submitted.map_err(|e| unconfirmed(op, &e.to_string(), reach))?;
        crate::storage_admin::refused_by_control_plane(op, &response)
    }
}

/// How far an entry must have got before it is acknowledged.
#[derive(Clone, Copy)]
enum Reach {
    /// Every voter has matched it: a hold must bind every node's reclaim.
    EveryVoter,
    /// It is committed: a node that lags an approval refuses.
    Majority,
}

/// The entry may be committed although this could not be confirmed; it is
/// then in force wherever it is applied. The caller must not take this as
/// success.
fn unconfirmed(op: &str, why: &str, reach: Reach) -> Status {
    let (what, retry) = match reach {
        Reach::EveryVoter => (
            "not confirmed on every node",
            "Retry: the command is idempotent",
        ),
        Reach::Majority if op == "CreateAccessKey" => (
            "not confirmed",
            "Revoke the key that the list shows and nobody has the secret of; then create another",
        ),
        Reach::Majority if op == "RevokeAccessKey" => (
            "not confirmed",
            "Retry until the list no longer has the key",
        ),
        Reach::Majority
            if matches!(
                op,
                "SetNamespaceRights"
                    | "SetTenantRights"
                    | "SetTenantProviders"
                    | "SetTenantServices"
            ) =>
        {
            ("not confirmed", "Look at them before you try again")
        }
        Reach::Majority if matches!(op, "ProposeForcedRemoval" | "AnswerForcedRemoval") => (
            "not confirmed",
            "Look at the list of requests before you try again",
        ),
        Reach::Majority if op == "CreateOrganization" => (
            "not confirmed",
            "Look at `tenant list`: if the name is there, it was made",
        ),
        Reach::Majority if op == "SetNodeDraining" => (
            "not confirmed",
            "Look at `drain status` before you try again",
        ),
        Reach::Majority if op == "RequestAccess" => (
            "not confirmed",
            "Ask again; the tenant may then see two requests",
        ),
        Reach::Majority
            if matches!(
                op,
                "CreateNamespace"
                    | "SetReadStaleness"
                    | "SetOperationRecords"
                    | "SetLongestPin"
                    | "SetCompression"
                    | "SetCryptoBoundary"
                    | "SetQuota"
                    | "SetSplitsByItself"
                    | "SetMaintenance"
                    | "SetMergesByItself"
                    | "KeepShards"
                    | "SetShardBounds"
                    | "SetAdvisoryPolicy"
                    | "SetCachePolicy"
                    | "RecordKeyShare"
                    | "RecordKeyCount"
            ) =>
        {
            ("not confirmed", "Retry")
        }
        Reach::Majority => ("not confirmed", "Give the same answer again"),
    };
    Status::unavailable(format!(
        "{op}: {what} ({why}); it may already be in force where applied. {retry}"
    ))
}

#[tonic::async_trait]
impl AccessRequestRegistry for ControlRaftRegistry {
    async fn record(&self, request: AccessRequest) -> Result<(), Status> {
        self.submit(
            "RequestAccess",
            ControlCommand::RecordAccessRequest { request },
            Reach::Majority,
        )
        .await
    }

    async fn answer(&self, request_id: &str, approve: bool) -> Result<(), Status> {
        self.submit(
            if approve {
                "ApproveAccess"
            } else {
                "DenyAccess"
            },
            ControlCommand::AnswerAccessRequest {
                request_id: request_id.to_owned(),
                approve,
                at_ms: wall_clock_ms(),
            },
            Reach::Majority,
        )
        .await
    }

    async fn get(&self, request_id: &str) -> Option<AccessRequest> {
        self.store.access_request(request_id).await
    }

    async fn all(&self) -> Vec<AccessRequest> {
        let state = self.store.state();
        let inner = state.inner.read().await;
        inner.access_requests.all().cloned().collect()
    }

    async fn caught_up(&self) -> Result<(), Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))
    }
}

impl From<RetentionHoldScope> for DurableHoldScope {
    fn from(scope: RetentionHoldScope) -> Self {
        match scope {
            RetentionHoldScope::Org(o) => Self::Org(o),
            RetentionHoldScope::Namespace(n) => Self::Namespace(n),
        }
    }
}

impl super::ControlStateMachine {
    /// What [`Self::is_held`] goes by: the holds that were set, by id, then those that the HIPAA
    /// tag makes, of tenants and of single namespaces.
    async fn known_holds(&self) -> Vec<KnownHold> {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let inner = self.inner.read().await;
        let set = inner.retention_holds.iter().map(|(id, hold)| KnownHold {
            set: Some((id.clone(), hold.at_ms)),
            scope: hold.scope.clone().into(),
        });
        let by_tag = |scope| KnownHold { set: None, scope };
        let tenants = inner.staleness.tenant_tags.iter();
        let tenants = tenants.filter(|(_, tags)| tags.contains(&Hipaa));
        let tenants = tenants.map(|(id, _)| by_tag(DurableHoldScope::Org(OrgId(*id))));
        let namespaces = inner.namespaces.iter();
        let namespaces = namespaces.filter(|(_, n)| n.fidelity.compliance_tags.contains(&Hipaa));
        let namespaces: std::collections::BTreeSet<_> =
            namespaces.map(|(named, _)| namespace_uuid(named)).collect();
        let namespaces = namespaces.into_iter();
        let namespaces = namespaces.map(|id| by_tag(DurableHoldScope::Namespace(id.to_string())));
        set.chain(tenants).chain(namespaces).collect()
    }
}

#[tonic::async_trait]
impl RetentionHoldRegistry for ControlRaftRegistry {
    async fn set_hold(&self, hold: DurableHold) -> Result<(), Status> {
        let scope = match hold.scope {
            DurableHoldScope::Org(o) => RetentionHoldScope::Org(o),
            DurableHoldScope::Namespace(n) => RetentionHoldScope::Namespace(n),
        };
        self.submit(
            "SetRetentionHold",
            ControlCommand::SetRetentionHold {
                hold_id: hold.hold_id,
                record: RetentionHoldRecord {
                    scope,
                    at_ms: wall_clock_ms(),
                    ttl_seconds: hold.ttl_seconds,
                    reason: hold.reason,
                },
            },
            Reach::EveryVoter,
        )
        .await
    }

    async fn release_hold(&self, hold_id: &str) -> Result<(), Status> {
        self.submit(
            "ReleaseRetentionHold",
            ControlCommand::ReleaseRetentionHold {
                hold_id: hold_id.to_owned(),
            },
            Reach::EveryVoter,
        )
        .await
    }

    async fn holds(&self) -> Result<Vec<KnownHold>, Status> {
        self.caught_up().await?;
        Ok(self.store.state().known_holds().await)
    }

    async fn hold_scope(&self, hold_id: &str) -> Option<DurableHoldScope> {
        self.store
            .retention_hold_scope(hold_id)
            .await
            .map(DurableHoldScope::from)
    }

    async fn hold_tenant(&self, scope: &DurableHoldScope) -> Option<kiseki_common::ids::OrgId> {
        match scope {
            DurableHoldScope::Org(org) => Some(*org),
            DurableHoldScope::Namespace(ns) => self.store.state().namespace_tenant(ns).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever changed something and does not know whether it was done has to look first:
    /// the same again could undo what somebody else did meanwhile.
    #[test]
    fn a_change_that_was_not_confirmed_says_what_to_do() {
        for op in [
            "SetNamespaceRights",
            "SetTenantRights",
            "SetTenantProviders",
            "SetTenantServices",
        ] {
            let said = unconfirmed(op, "no answer", Reach::Majority);
            assert!(said
                .message()
                .ends_with("Look at them before you try again"));
        }
        let said = unconfirmed("CreateOrganization", "no answer", Reach::Majority);
        let look = "Look at `tenant list`: if the name is there, it was made";
        assert!(said.message().ends_with(look), "{said}");
        let said = unconfirmed("SetNodeDraining", "no answer", Reach::Majority);
        let advice = "Look at `drain status` before you try again";
        assert!(said.message().ends_with(advice));
    }

    /// Whoever asks all nodes asks those there are, each where it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_came_later_is_asked_too() {
        use super::super::access_keys::tests::access_keys_from;
        let there = access_keys_from(std::sync::Arc::default()).await.registry;
        let at = |id: u64, port: u16| (id, format!("localhost:{port}"));
        let nodes = crate::cluster_nodes::answering([at(1, 1), at(2, 2)]);
        let registry = ControlRaftRegistry::new(Arc::clone(&there.store), 1);
        let registry = registry.with_forwarding(nodes.clone(), None);
        assert_eq!(registry.other_nodes().collect::<Vec<_>>(), [2]);
        assert_eq!(registry.addr_of(2).as_deref(), Some("localhost:2"));
        let now = crate::cluster_nodes::with([at(1, 1), at(2, 20), at(3, 3)], |at, addr| {
            at.admin = Some(addr);
        });
        nodes.replace(now);
        assert_eq!(registry.other_nodes().collect::<Vec<_>>(), [2, 3]);
        assert_eq!(registry.addr_of(2).as_deref(), Some("localhost:20"));
        assert_eq!(registry.addr_of(3).as_deref(), Some("localhost:3"));
    }

    /// ADR-051, `I-C2b`: what a cluster admin is shown is what removal goes by: the holds that
    /// somebody set, and those that the HIPAA tag makes, of a tenant or of one namespace.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_hold_there_is_is_listed() {
        use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
        use super::super::commands::{NamespaceFidelity, RetentionHoldRecord, RetentionHoldScope};
        use kiseki_common::ids::NamespaceId;
        use kiseki_composition::namespace::ComplianceTag::{Gdpr, Hipaa};
        let registry = access_keys_from(std::sync::Arc::default()).await.registry;
        let state = registry.store.state();
        assert_eq!(registry.holds().await.unwrap(), [] as [KnownHold; 0]);
        let patients = NamespaceId::named("patients");
        let scope = RetentionHoldScope::Org(OTHER);
        let hold = RetentionHoldRecord {
            scope,
            at_ms: 5,
            ttl_seconds: 0,
            reason: String::new(),
        };
        let namespace = |named: &str, tags| ControlCommand::CreateNamespace {
            namespace_id: named.into(),
            tenant_id: OTHER,
            shards: Vec::new(),
            fidelity: NamespaceFidelity {
                compliance_tags: vec![tags],
                ..NamespaceFidelity::default()
            },
        };
        let tag = |tenant_id, tag| ControlCommand::RecordTenantTags {
            tenant_id,
            tags: vec![tag],
        };
        for cmd in [
            ControlCommand::SetRetentionHold {
                hold_id: "h".into(),
                record: hold,
            },
            namespace(&patients.0.to_string(), Hipaa),
            namespace("free", Gdpr),
            tag(TENANT, Hipaa),
            tag(OTHER, Gdpr),
        ] {
            state.apply_for_tests(&cmd).await;
        }
        let (by_hand, by_tag) = (|id: &str, at| Some((id.to_owned(), at)), None);
        let want = [
            (by_hand("h", 5), DurableHoldScope::Org(OTHER)),
            (by_tag.clone(), DurableHoldScope::Org(TENANT)),
            (by_tag, DurableHoldScope::Namespace(patients.0.to_string())),
        ]
        .map(|(set, scope)| KnownHold { set, scope });
        assert_eq!(registry.holds().await.unwrap(), want);
        assert!(state.is_held(OTHER, patients).await);

        registry.store.raft().shutdown().await.expect("shut down");
        let old = registry.holds().await.unwrap_err();
        assert_eq!(old.code(), tonic::Code::Unavailable);
        assert!(registry.caught_up().await.is_err());
    }
}
