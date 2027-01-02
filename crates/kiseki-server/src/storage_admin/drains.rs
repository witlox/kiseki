//! The calls that take a node out of the cluster, and keep it after all (ADR-035).

use std::collections::BTreeSet;

use kiseki_audit::{audit_text, AuditText};
use kiseki_common::ids::NodeId;
use tonic::Status;

use super::StorageAdminGrpc;
use crate::cluster_control::current::CATCH_UP_WAIT;
use crate::cluster_control::maintenance::MaintenanceAdmin;
use crate::cluster_control::ControlCommand;

/// `I-N4`: how many nodes may take what a drained one has, and how many it takes. That holds for
/// chunks as well as for voters (D28k): each piece on the node moves to one that does not drain.
pub(crate) fn who_takes_over(
    nodes: &[u64],
    draining: &BTreeSet<NodeId>,
    target: u64,
) -> (usize, usize) {
    let others = nodes.iter().filter(|n| {
        let draining = draining.contains(&NodeId(**n));
        **n != target && crate::leaders::takes_a_slot(draining)
    });
    let copies = kiseki_chunk_cluster::defaults_for(nodes.len()).copies;
    let needed = crate::drain_driver::DRAIN_RF.max(usize::from(copies));
    (others.count(), needed)
}

impl StorageAdminGrpc {
    /// The control plane as it stands, if this node leads it and `node` is one of the cluster's
    /// and not out yet. Otherwise nothing is recorded.
    async fn of_node(&self, node: u64) -> Result<&MaintenanceAdmin, Status> {
        let control = self.maintenance.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group drains no node")
        })?;
        control.leads().await?;
        if !self.cluster_nodes.who_can_have().contains(node) {
            return Err(Status::not_found(format!("unknown node {node}")));
        }
        let current = control.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(format!("node {node}: {e}")))?;
        if control
            .store
            .state()
            .evicted_nodes()
            .await
            .contains(&NodeId(node))
        {
            return Err(Status::failed_precondition(format!(
                "node {node} is out of the cluster for good (I-N1); nothing was changed"
            )));
        }
        Ok(control)
    }

    /// `I-N6`, route (a): recorded before and after, in the name of `admin`.
    async fn turn_drain(
        &self,
        control: &MaintenanceAdmin,
        admin: &str,
        node: u64,
        draining: bool,
    ) -> Result<(), Status> {
        let node_id = NodeId(node);
        let action = if draining {
            audit_text!["node ", node, ": Active -> Draining"]
        } else {
            audit_text!["node ", node, ": drain cancelled (I-N7)"]
        };
        let cmd = ControlCommand::SetNodeDraining { node_id, draining };
        let set = control.registry.at_leader("SetNodeDraining", cmd);
        self.audited(admin, None, action, set, |()| AuditText::default())
            .await
    }

    /// Refused unless the others can take what the node has (`I-N4`). Each shard's leader then
    /// moves the node's voter slot to a learner that has caught up before it removes the node
    /// (`drain_driver`, `I-N2`, `I-N3`).
    pub(super) async fn begin_drain(&self, admin: &str, node: u64) -> Result<(), Status> {
        // Until it is in force: two at once would each count the other among those that stay.
        let _alone = self.one_drain.lock().await;
        let control = self.of_node(node).await?;
        let draining = control.store.state().draining_nodes().await;
        if draining.contains(&NodeId(node)) {
            return Err(Status::failed_precondition(format!(
                "node {node} drains already; nothing was changed"
            )));
        }
        let (others, needed) =
            who_takes_over(self.cluster_nodes.who_may_get().ids(), &draining, node);
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        if !kiseki_control::node_drain_kernel::can_drain_node(count(others), 1, count(needed)) {
            self.audit_admin_action(
                admin,
                audit_text![
                    "node ",
                    node,
                    ": DrainRefused (I-N4: ",
                    others,
                    " other nodes not draining, RF=",
                    needed,
                    ")"
                ],
            );
            return Err(Status::failed_precondition(format!(
                "DrainRefused: insufficient capacity to maintain RF={needed} ({others} other \
                 nodes are not draining); add a node first (I-N4)"
            )));
        }
        self.turn_drain(control, admin, node, true).await
    }

    /// `I-N7`: replacements that were made stay.
    pub(super) async fn cancel_drain_of(&self, admin: &str, node: u64) -> Result<(), Status> {
        let _alone = self.one_drain.lock().await;
        let control = self.of_node(node).await?;
        let draining = control.store.state().draining_nodes().await;
        if !draining.contains(&NodeId(node)) {
            return Err(Status::failed_precondition(format!(
                "node {node} does not drain; nothing was changed"
            )));
        }
        self.turn_drain(control, admin, node, false).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
    use kiseki_audit::testing::RefusingAudit;
    use kiseki_common::cluster_nodes::NodeAddresses;
    use kiseki_proto::v1 as pb;
    use kiseki_proto::v1::storage_admin_service_server::StorageAdminService;
    use tonic::{Code, Request};

    use super::super::AdminIdentity;
    use super::*;

    pub(crate) async fn cluster(
        nodes: u64,
        audit: Arc<dyn AuditOps + Send + Sync>,
    ) -> StorageAdminGrpc {
        let kept = crate::cluster_control::maintenance::tests::alone().await;
        StorageAdminGrpc::for_tests()
            .with_cluster(crate::cluster_nodes::numbered(1..=nodes), 1)
            .with_maintenance(kept)
            .with_audit(audit)
    }

    async fn draining(grpc: &StorageAdminGrpc) -> Vec<u64> {
        let kept = grpc.maintenance.as_ref().unwrap();
        let all = kept.store.state().draining_nodes().await;
        all.into_iter().map(|n| n.0).collect()
    }

    fn by_alice<T>(ask: T) -> Request<T> {
        let mut ask = Request::new(ask);
        ask.extensions_mut()
            .insert(AdminIdentity("CN=alice".into()));
        ask
    }

    async fn drain(grpc: &StorageAdminGrpc, node_id: u64) -> Result<(), Status> {
        let ask = by_alice(pb::DrainNodeRequest { node_id });
        grpc.drain_node(ask).await.map(drop)
    }

    async fn cancel(grpc: &StorageAdminGrpc, node_id: u64) -> Result<(), Status> {
        let ask = by_alice(pb::CancelDrainRequest { node_id });
        grpc.cancel_drain(ask).await.map(drop)
    }

    /// Who did what.
    fn trail(log: &AuditLog) -> Vec<(String, String)> {
        let all = log.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        let all = all.into_iter();
        all.map(|e| (e.actor.into_string(), e.description.into_string()))
            .collect()
    }

    /// `I-N6`: the trail names the admin, before and after.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_drain_and_its_end_are_recorded_with_the_name_of_the_admin() {
        let log = Arc::new(AuditLog::new());
        let grpc = cluster(5, Arc::clone(&log) as _).await;
        drain(&grpc, 5).await.expect("drains");
        assert_eq!(draining(&grpc).await, [5]);
        cancel(&grpc, 5).await.expect("stays");
        assert_eq!(draining(&grpc).await, [0; 0]);
        let said = [
            "node 5: Active -> Draining: requested",
            "node 5: Active -> Draining: applied",
            "node 5: drain cancelled (I-N7): requested",
            "node 5: drain cancelled (I-N7): applied",
        ];
        let said = said.map(|line| ("CN=alice".to_owned(), line.to_owned()));
        assert_eq!(trail(&log), said);
    }

    /// D29d(d), route (a).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_drain_that_cannot_be_recorded_is_not_begun() {
        let grpc = cluster(5, Arc::new(RefusingAudit)).await;
        let refused = drain(&grpc, 5).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unavailable);
        assert_eq!(draining(&grpc).await, [0; 0]);
        set(&grpc, drains(5)).await;
        let refused = cancel(&grpc, 5).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unavailable);
        assert_eq!(draining(&grpc).await, [5]);
    }

    /// `I-N4`: a node that came later can take over, and can itself be drained.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_came_later_counts_for_a_drain() {
        let grpc = cluster(3, Arc::new(AuditLog::new())).await;
        let refused = drain(&grpc, 3).await.unwrap_err();
        assert!(refused.message().contains("DrainRefused"), "{refused}");
        let unknown = drain(&grpc, 4).await.unwrap_err();
        assert_eq!(unknown.code(), Code::NotFound);
        let four = (1..=4).map(|id| (id, NodeAddresses::default())).collect();
        grpc.cluster_nodes.replace(four);
        drain(&grpc, 3).await.expect("three others are there");
        cancel(&grpc, 3).await.expect("stays");
        drain(&grpc, 4).await.expect("it can go, too");
        assert_eq!(draining(&grpc).await, [4]);
    }

    fn drains(node: u64) -> ControlCommand {
        ControlCommand::SetNodeDraining {
            node_id: NodeId(node),
            draining: true,
        }
    }

    async fn set(grpc: &StorageAdminGrpc, cmd: ControlCommand) {
        let kept = grpc.maintenance.as_ref().unwrap();
        kept.store.submit(cmd).await.unwrap();
    }

    /// What changes nothing is not recorded as done (`I-N6`), least of all for a node that is out
    /// (`I-N1`).
    #[tokio::test(flavor = "multi_thread")]
    async fn what_would_change_nothing_is_refused_and_not_recorded() {
        let log = Arc::new(AuditLog::new());
        let grpc = cluster(6, Arc::clone(&log) as _).await;
        let why = |refused: Result<(), Status>| {
            let refused = refused.unwrap_err();
            assert_eq!(refused.code(), Code::FailedPrecondition);
            refused.message().to_owned()
        };
        assert!(why(cancel(&grpc, 5).await).starts_with("node 5 does not drain;"));
        set(&grpc, drains(5)).await;
        assert!(why(drain(&grpc, 5).await).starts_with("node 5 drains already;"));
        let node_id = NodeId(5);
        set(&grpc, ControlCommand::SetNodeEvicted { node_id }).await;
        for refused in [drain(&grpc, 5).await, cancel(&grpc, 5).await] {
            assert!(why(refused).starts_with("node 5 is out of the cluster for good"));
        }
        assert_eq!(trail(&log), []);
    }

    /// A node that went out just before the answer was applied: the record says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_is_out_when_it_is_applied_is_not_recorded_as_kept() {
        let log = Arc::new(AuditLog::new());
        let grpc = cluster(6, Arc::clone(&log) as _).await;
        let node_id = NodeId(5);
        for cmd in [drains(5), ControlCommand::SetNodeEvicted { node_id }] {
            set(&grpc, cmd).await;
        }
        let control = grpc.maintenance.as_ref().unwrap();
        let refused = grpc.turn_drain(control, "CN=alice", 5, false).await;
        assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
        let (_, what) = trail(&log).pop().unwrap();
        let begins = "node 5: drain cancelled (I-N7): refused: ";
        assert!(what.starts_with(begins), "{what}");
    }

    /// `I-N4`: of two at the same moment only one may go when the others cannot take both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_drains_at_once_do_not_both_pass() {
        for _ in 0..5 {
            let grpc = cluster(4, Arc::new(AuditLog::new())).await;
            let (a, b) = tokio::join!(drain(&grpc, 3), drain(&grpc, 4));
            assert!(a.is_ok() != b.is_ok(), "{a:?} {b:?}");
            assert_eq!(draining(&grpc).await.len(), 1);
        }
    }

    /// `I-N4`: also for a second one, when the first has left just enough.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_drain_that_the_others_cannot_take_is_refused_and_recorded() {
        let log = Arc::new(AuditLog::new());
        let grpc = cluster(4, Arc::clone(&log) as _).await;
        drain(&grpc, 4).await.expect("three are left");
        let refused = drain(&grpc, 3).await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        let why = refused.message();
        assert!(why.starts_with("DrainRefused: insufficient"), "{why}");
        assert_eq!(draining(&grpc).await, [4]);
        let (who, what) = trail(&log).pop().unwrap();
        assert_eq!(who, "CN=alice");
        let line = "node 3: DrainRefused (I-N4: 2 other nodes not draining, RF=3)";
        assert_eq!(what, line);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_is_not_in_the_cluster_is_neither_drained_nor_recorded() {
        let log = Arc::new(AuditLog::new());
        let grpc = cluster(5, Arc::clone(&log) as _).await;
        for refused in [drain(&grpc, 99).await, cancel(&grpc, 99).await] {
            assert_eq!(refused.unwrap_err().code(), Code::NotFound);
        }
        assert_eq!(trail(&log), []);
        let alone = StorageAdminGrpc::for_tests();
        for refused in [drain(&alone, 1).await, cancel(&alone, 1).await] {
            assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
        }
    }

    /// Nobody but a cluster admin: not the other roles, and not a node.
    #[test]
    fn who_may_drain() {
        use kiseki_transport::roles::AdminRole;
        for rpc in ["DrainNode", "CancelDrain"] {
            assert!(super::super::role_may_call(AdminRole::ClusterAdmin, rpc));
            for role in [AdminRole::SreOnCall, AdminRole::SreIncidentResponse] {
                assert!(!super::super::role_may_call(role, rpc), "{rpc}");
            }
            let refused = super::super::authorize(None, rpc).unwrap_err();
            assert_eq!(refused.code(), Code::PermissionDenied);
        }
    }

    /// A certificate authority, and what signs for it.
    struct Ca(String, rcgen::Issuer<'static, rcgen::KeyPair>);

    impl Ca {
        fn new() -> Self {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let key = rcgen::KeyPair::generate().unwrap();
            let pem = params.self_signed(&key).unwrap().pem();
            Self(pem, rcgen::Issuer::new(params, key))
        }

        /// A certificate for `localhost` and its key.
        fn sign(&self, name: &str, unit: &str) -> (String, String) {
            let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
            let named = &mut params.distinguished_name;
            named.push(rcgen::DnType::CommonName, name);
            named.push(rcgen::DnType::OrganizationalUnitName, unit);
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = params.signed_by(&key, &self.1).unwrap();
            (cert.pem(), key.serialize_pem())
        }
    }

    /// A node with TLS, served as `runtime` serves it: a caller without a certificate, or with
    /// one of somebody else, drains nothing, and the trail has the name in the admin's.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_tls_only_the_certificate_of_an_admin_drains_a_node() {
        use crate::storage_admin::StorageAdminAuthz;
        use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient as Client;
        use kiseki_proto::v1::storage_admin_service_server::StorageAdminServiceServer as Served;
        use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity, Server};

        /// Once in 10,000 times a client that is turned away in the handshake never hears of it
        /// (seen 2027-01-02), so each call has a limit, as the tool's have.
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let log = Arc::new(AuditLog::new());
        let grpc = cluster(5, Arc::clone(&log) as _).await;
        let control = grpc.maintenance.clone().unwrap();
        let ca = Ca::new();
        let (cert, key) = ca.sign("node", "fabric");
        let tls = kiseki_transport::TlsConfig::server_config(
            ca.0.as_bytes(),
            cert.as_bytes(),
            key.as_bytes(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let incoming =
            kiseki_transport::grpc_tls::incoming(listener, &Arc::new(tls.unwrap()), "test");
        let service = StorageAdminAuthz::new(Served::new(grpc));
        let server = Server::builder().add_service(service);
        tokio::spawn(server.serve_with_incoming(incoming));

        let ask = || pb::DrainNodeRequest { node_id: 5 };
        let with = |who: Option<(&str, &str)>| {
            let tls = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(&ca.0));
            let tls = match who {
                Some((name, unit)) => {
                    let (cert, key) = ca.sign(name, unit);
                    tls.identity(Identity::from_pem(cert, key))
                }
                None => tls,
            };
            let there = Endpoint::from_shared(format!("https://localhost:{port}")).unwrap();
            there.tls_config(tls).unwrap().timeout(LIMIT)
        };
        let plain = Endpoint::from_shared(format!("http://localhost:{port}")).unwrap();
        let plain = plain.timeout(LIMIT);
        for endpoint in [plain, with(None)] {
            let refused = match endpoint.connect().await {
                Ok(channel) => Client::new(channel).drain_node(ask()).await.is_err(),
                Err(_) => true,
            };
            assert!(refused);
        }
        for who in [("bob", "tenant-admin"), ("carol", "sre-incident-response")] {
            let channel = with(Some(who)).connect().await.unwrap();
            let refused = Client::new(channel).drain_node(ask()).await.unwrap_err();
            assert_eq!(refused.code(), Code::PermissionDenied, "{who:?}");
        }
        assert_eq!(trail(&log), []);
        assert!(control.store.state().draining_nodes().await.is_empty());

        let channel = with(Some(("alice", "admin"))).connect().await.unwrap();
        Client::new(channel)
            .drain_node(ask())
            .await
            .expect("drains");
        let who: Vec<_> = trail(&log).into_iter().map(|(who, _)| who).collect();
        assert_eq!(who, ["CN=alice", "CN=alice"]);
    }
}
