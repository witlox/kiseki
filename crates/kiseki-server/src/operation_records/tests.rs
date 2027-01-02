//! Three members of an audit group, each with its own certificate, over real connections.

use std::collections::BTreeMap;

use kiseki_audit::operations::group::Asked;
use kiseki_audit::operations::ledger::{Change, Remove};
use kiseki_audit::operations::merge::List;
use kiseki_audit::operations::ship::{FileId, Group, HandOver, Start, Stored};
use kiseki_audit::operations::{Operation, Outcome, Record, Surface, Who};
use kiseki_common::ids::{CompositionId, OrgId};
use kiseki_transport::config::TlsConfig;

use super::*;
use crate::storage_admin::StorageAdminGrpc;

struct Pki {
    ca: String,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
}

impl Pki {
    fn new() -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut ca = rcgen::CertificateParams::new(vec![]).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        Self {
            ca: ca.self_signed(&key).unwrap().pem(),
            issuer: rcgen::Issuer::new(ca, key),
        }
    }

    /// Certificate and key of the storage node `host`.
    fn node(&self, host: &str) -> (String, String) {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        let uri = format!("spiffe://cluster/fabric/{host}");
        p.subject_alt_names
            .push(rcgen::SanType::URI(uri.as_str().try_into().unwrap()));
        let cert = p.signed_by(&key, &self.issuer).unwrap().pem();
        (cert, key.serialize_pem())
    }
}

struct Cluster {
    pki: Pki,
    stores: BTreeMap<u64, Arc<OpenRaftAuditStore>>,
    admin: Vec<(u64, String)>,
    listeners: Vec<tokio::task::JoinHandle<Result<(), std::io::Error>>>,
}

fn host(node: u64) -> String {
    format!("127.0.0.{node}")
}

impl Cluster {
    async fn new() -> Self {
        let pki = Pki::new();
        let mut peers = BTreeMap::new();
        for node in 1..=3 {
            let free = std::net::TcpListener::bind((host(node), 0)).unwrap();
            peers.insert(node, free.local_addr().unwrap().to_string());
        }
        let (mut stores, mut admin, mut listeners) = (BTreeMap::new(), Vec::new(), Vec::new());
        for (node, addr) in &peers {
            let store = OpenRaftAuditStore::new(*node, &peers, None).await.unwrap();
            let store = Arc::new(store);
            listeners.push(store.spawn_rpc_server(addr.clone()));
            let grpc = StorageAdminGrpc::for_tests()
                .with_cluster(crate::cluster_nodes::numbered(1..=3), *node)
                .with_operation_records(OperationRecords::new(Arc::clone(&store)));
            stores.insert(*node, store);
            let (cert, key) = pki.node(&host(*node));
            let tls = TlsConfig::server_config(pki.ca.as_bytes(), cert.as_bytes(), key.as_bytes());
            let tls = Arc::new(tls.unwrap());
            let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = door.local_addr().unwrap().port();
            admin.push((*node, format!("localhost:{port}")));
            let service = pb::storage_admin_service_server::StorageAdminServiceServer::new(grpc);
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(service)
                    .serve_with_incoming(kiseki_transport::grpc_tls::incoming(door, &tls, "test")),
            );
        }
        Self {
            pki,
            stores,
            admin,
            listeners,
        }
    }

    /// Whom the nodes `of` all call the leader.
    async fn leader(&self, of: &[u64]) -> u64 {
        for _ in 0..600 {
            assert!(self.listeners.iter().all(|l| !l.is_finished()));
            let mut seen = Vec::new();
            for node in of {
                seen.push(self.stores[node].current_leader().await);
            }
            match seen[0] {
                Some(leader) if of.contains(&leader) && seen.iter().all(|s| *s == seen[0]) => {
                    return leader;
                }
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        panic!("no leader");
    }

    /// The way of `node`, which shows the certificate of `shows`.
    fn way(&self, node: u64, shows: &str) -> Asked<ToTheLeader> {
        let (cert, key) = self.pki.node(shows);
        let others = GrpcForwardTransport::new(
            crate::cluster_nodes::answering(self.admin.clone()),
            self.pki.ca.as_bytes(),
            cert.as_bytes(),
            key.as_bytes(),
        );
        Asked(ToTheLeader {
            group: Arc::clone(&self.stores[&node]),
            node,
            others: Arc::new(others.unwrap()),
        })
    }
}

fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(1))
}

pub fn begun(sequence: u64) -> Record {
    Record {
        sequence,
        at_ms: 5,
        surface: Surface::S3,
        operation: Operation::Write,
        outcome: Outcome::Begun,
        begun: None,
        tenant: tenant(),
        who: Who {
            principal: "someone".into(),
            identity: None,
        },
        namespace: None,
        object: None,
        workflow: None,
        token: None,
        bytes: 0,
    }
}

fn start(count: u64) -> Start {
    Start {
        spool: uuid::Uuid::from_u128(70),
        before: count.checked_sub(2),
        incarnation: count - 1,
    }
}

pub fn file(node: u64, number: u64) -> HandOver {
    let start = start(1);
    let at = |number| FileId { start, number };
    HandOver {
        node: NodeId(node),
        after: (number > 1).then(|| at(number - 1)),
        file: at(number),
        complete_to_ms: number * 10,
        ended: false,
        segments: vec![Stored {
            tenant: tenant(),
            object: CompositionId(uuid::Uuid::from_u128(u128::from(node * 100 + number))),
            hash: [0; 32],
            ended_ms: (number, number),
            sequences: (number, number),
            level: 0,
            records: 1,
            bytes: 1,
        }],
        damaged: false,
        left: vec![],
        lost: vec![],
        missing_ms: None,
    }
}

/// Every node gets through to the leader, with its own records and no one else's, and goes
/// on when another one leads.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_node_reaches_the_leader_with_its_own_records() {
    let cluster = Cluster::new().await;
    let leader = cluster.leader(&[1, 2, 3]).await;
    for node in 1..=3 {
        let way = cluster.way(node, &host(node));
        for number in 1..=16 {
            way.hand_over(file(node, number)).await.unwrap();
        }
        let records = vec![begun(20), begun(1021)];
        let spool = start(1).spool;
        assert_eq!(way.begun(NodeId(node), spool, records).await, Ok(vec![]));
        let position = way.position(NodeId(node), start(2)).await.unwrap();
        assert_eq!(position.last, Some(file(node, 16).file));
        assert_eq!(position.begun, [(spool, begun(20))]);
        let rows = way.mergeable(NodeId(node), Vec::new()).await.unwrap();
        let from: Vec<_> = rows[0].iter().map(|s| s.object).collect();
        assert_eq!(from.len(), 16);
        let into = Stored {
            object: CompositionId(uuid::Uuid::from_u128(u128::from(node))),
            sequences: (1, 16),
            level: 1,
            ..rows[0][0]
        };
        assert_eq!(way.merge(NodeId(node), from, into).await, Ok(true));
        let rows = way.mergeable(NodeId(node), Vec::new()).await.unwrap();
        assert_eq!(rows, Vec::<Vec<_>>::new());
        // A gap is refused by the group, wherever it leads.
        assert!(way.hand_over(file(node, 30)).await.is_err());
    }

    let [one, other] = [1, 2, 3]
        .map(|n| (n != leader).then_some(n))
        .into_iter()
        .flatten()
        .collect::<Vec<u64>>()[..]
    else {
        panic!("three nodes");
    };
    // About another node, and somebody who is no member.
    let way = cluster.way(one, &host(one));
    let error = way.hand_over(file(other, 17)).await.unwrap_err();
    assert!(error.0.contains("its own records only"), "{error}");
    // A node may not say that records are old enough to go.
    let removal = Ask::Change(Change::Remove(Remove {
        node: NodeId(one),
        tenant: tenant(),
        to_ms: 2,
        at_ms: u64::MAX,
    }));
    let error = way.0.ask(removal).await.unwrap_err();
    assert!(error.0.contains("only the group's leader"), "{error}");
    let way = cluster.way(one, &host(9));
    assert!(way.position(NodeId(one), start(1)).await.is_err());

    // The leader is gone: another one has everything, and takes what comes next.
    cluster.stores[&leader].shutdown().await;
    // Who asks at once meets no leader, and waits for one.
    let at_once = cluster.way(one, &host(one));
    at_once.hand_over(file(one, 17)).await.unwrap();
    let next = cluster.leader(&[one, other]).await;
    for node in [one, other] {
        let way = cluster.way(node, &host(node));
        if node == other {
            way.hand_over(file(node, 17)).await.unwrap();
        }
        let position = way.position(NodeId(node), start(3)).await.unwrap();
        assert_eq!(position.begun.len(), 2, "{node} asks {next}");
    }
}
