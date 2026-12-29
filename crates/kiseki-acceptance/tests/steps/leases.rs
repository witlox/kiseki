//! Leases on files (`I-NG10`, `I-NG12`, ADR-042 §9.1): clients of two servers of a running
//! cluster, which share nothing but the log.

use std::time::{Duration, Instant};

use cucumber::{then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::native_contract::posix_errno::Fenced;
use kiseki_proto::v1::native as np;
use np::acquire_lease_response::Outcome;
use np::gateway_data_service_client::GatewayDataServiceClient;
use np::under_lease_request::Request;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Status};

use super::client_mount::OWNER;
use super::cluster_harness::ClusterHarness;
use super::identity::records::trail;
use super::multi_node_admin::split_shard;
use super::native_gateway::{ctrl, dial_node, ns_id};
use crate::KisekiWorld;

const NODES: [u64; 3] = [1, 2, 3];
/// A split takes every other name, and which ones is not known here.
const FILES: usize = 12;
/// Long enough for all files to be leased and written to before the first is over.
const CUT_OFF_MS: u64 = 10_000;
const LONG_MS: u64 = 120_000;
/// A leader is elected and counts anew, or a shard is cut, and a lease is over.
const PATIENCE: Duration = Duration::from_secs(60);

/// What the first client has.
#[derive(Debug, Default)]
pub struct Leases {
    ns: Option<NamespaceId>,
    /// Where the first client is, and the second.
    at: [u64; 2],
    held: Vec<Held>,
}

#[derive(Debug)]
struct Held {
    name: String,
    file: np::Node,
    lease: np::LeaseGrant,
}

fn cluster(w: &KisekiWorld) -> &ClusterHarness {
    w.cluster.cluster_guard.as_deref().expect("a cluster")
}

struct Client {
    rpc: GatewayDataServiceClient<Channel>,
    ns: NamespaceId,
}

/// What the server says when the cluster is not ready to do it. The client asks again.
fn not_now(why: &Status) -> bool {
    matches!(why.code(), Code::Unavailable | Code::DeadlineExceeded)
}

impl Client {
    async fn of(w: &KisekiWorld, node: u64, ns: NamespaceId) -> Self {
        let harness = cluster(w);
        let channel = if let Some(certs) = harness.mtls_certs() {
            let cert = certs.mint_kiseki_tenant_cert(&OWNER.to_string());
            let dialled = dial_node(harness, node, &cert.cert_pem, &cert.key_pem).await;
            dialled.expect("the native port")
        } else {
            let port = harness.node(node).ports.grpc_data;
            let to = Endpoint::from_shared(format!("http://127.0.0.1:{port}"));
            to.expect("a URI").connect_lazy()
        };
        let rpc = GatewayDataServiceClient::new(channel);
        Self { rpc, ns }
    }

    fn control() -> Option<np::ControlFields> {
        Some(ctrl(OrgId(OWNER), None, ""))
    }

    async fn create(&self, name: &str) -> np::Node {
        let ask = np::CreateRequest {
            control: Self::control(),
            namespace_id: Some(ns_id(self.ns)),
            parent: Some(np::Node {
                kind: np::NodeKind::Root.into(),
                id: vec![],
            }),
            name: name.into(),
            mode: np::CreateMode::Open.into(),
            ..Default::default()
        };
        let until = Instant::now() + PATIENCE;
        let made = loop {
            match self.rpc.clone().create(ask.clone()).await {
                Err(why) if not_now(&why) && Instant::now() < until => {}
                told => break told.unwrap_or_else(|why| panic!("{name}: {why}")),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let attr = made.into_inner().attr.expect("attributes");
        attr.node.expect("a node")
    }

    async fn take(&self, file: &np::Node, ttl_ms: u64) -> Result<Outcome, Status> {
        let ask = np::AcquireLeaseRequest {
            control: Self::control(),
            namespace_id: Some(ns_id(self.ns)),
            node: Some(file.clone()),
            mode: np::LeaseMode::Write.into(),
            requested_ttl_ms: ttl_ms,
        };
        let told = self.rpc.clone().acquire_lease(ask).await?;
        Ok(told.into_inner().outcome.expect("an outcome"))
    }

    /// Take the lease when whoever has it is out of time.
    async fn take_after(&self, file: &np::Node) -> np::LeaseGrant {
        let until = Instant::now() + PATIENCE;
        loop {
            match self.take(file, LONG_MS).await {
                Ok(Outcome::Grant(lease)) => return lease,
                Err(why) if !not_now(&why) => panic!("{why}"),
                told => assert!(Instant::now() < until, "{told:?}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// The same request again while the cluster is not ready.
    async fn under(&self, held: &Held, request: Request) -> Result<(), Status> {
        let ask = np::UnderLeaseRequest {
            proofs: vec![np::LeaseProof {
                node: Some(held.file.clone()),
                lease_id: held.lease.lease_id.clone(),
                fencing_token: held.lease.fencing_token,
            }],
            request: Some(request),
        };
        let until = Instant::now() + PATIENCE;
        loop {
            match self.rpc.clone().under_lease(ask.clone()).await {
                Err(why) if not_now(&why) && Instant::now() < until => {}
                told => return told.map(drop),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn write(&self, file: &np::Node, data: &str) -> Request {
        Request::Write(np::WriteRequest {
            control: Self::control(),
            namespace_id: Some(ns_id(self.ns)),
            node: Some(file.clone()),
            offset: 0,
            data: data.into(),
            stable: false,
        })
    }

    fn fsync(&self, file: &np::Node) -> Request {
        Request::Fsync(np::FsyncRequest {
            control: Self::control(),
            namespace_id: Some(ns_id(self.ns)),
            node: Some(file.clone()),
        })
    }

    async fn read(&self, file: &np::Node) -> Result<String, Status> {
        let ask = np::ReadRequest {
            control: Self::control(),
            namespace_id: Some(ns_id(self.ns)),
            node: Some(file.clone()),
            offset: 0,
            length: 1 << 20,
        };
        let read = self.rpc.clone().read(ask).await?.into_inner();
        Ok(String::from_utf8_lossy(&read.data).into_owned())
    }
}

/// The current token, as whoever has none that is good is told.
fn current(told: &Result<(), Status>) -> u64 {
    let Err(why) = told else {
        panic!("I-NG12: done, although the lease is another's");
    };
    assert_eq!(why.code(), Code::Aborted, "I-NG12: {why}");
    let fenced = Fenced::read(why.message()).unwrap_or_else(|| panic!("I-NG12: {why}"));
    assert_ne!(fenced.taken, Some(true), "I-NG12: {why}");
    fenced.current
}

/// Who leads the namespace's shard, as a node says that has a leader.
async fn leader(w: &KisekiWorld) -> u64 {
    let shard = &w.cluster.name_index_state["fwd_shard_ids"];
    let until = Instant::now() + PATIENCE;
    loop {
        for node in cluster(w).nodes() {
            let url = node.admin_url(&format!("cluster/shards/{shard}/leader"));
            let Ok(told) = node.http.get(&url).send().await else {
                continue;
            };
            let told: serde_json::Value = told.json().await.unwrap_or_default();
            if let Some(leader) = told["leader_id"].as_u64() {
                return leader;
            }
        }
        assert!(Instant::now() < until, "{shard} has no leader");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[when("a client takes a lease on each of 12 files, writes to them, and is cut off before it stores that")]
async fn when_cut_off(w: &mut KisekiWorld) {
    let bucket = &w.cluster.name_index_state["fwd_bucket"];
    let ns = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes());
    let ns = NamespaceId(ns);
    // The clients are not at the leader, so that it can go.
    let leader = leader(w).await;
    let others: Vec<u64> = NODES.into_iter().filter(|n| *n != leader).collect();
    let at = [others[0], others[1]];
    let (first, second) = (
        Client::of(w, at[0], ns).await,
        Client::of(w, at[1], ns).await,
    );
    let mut held = Vec::new();
    for n in 0..FILES {
        let name = format!("leased-{n}");
        let file = first.create(&name).await;
        let lease = match first.take(&file, CUT_OFF_MS).await {
            Ok(Outcome::Grant(lease)) => lease,
            told => panic!("{name}: {told:?}"),
        };
        let one = Held { name, file, lease };
        let write = first.write(&one.file, "of the first, who was cut off");
        first.under(&one, write).await.expect("written");
        held.push(one);
    }
    // The other server knows it from the log, and does not say who has it.
    let last = &held[FILES - 1];
    let told = second.take(&last.file, LONG_MS).await;
    let Ok(Outcome::Held(np::LeaseHeld { ttl_remaining_ms })) = told else {
        panic!("I-NG10: two have a lease on {}: {told:?}", last.name);
    };
    assert!((1..=CUT_OFF_MS).contains(&ttl_remaining_ms));
    w.cluster.leases = Leases {
        ns: Some(ns),
        at,
        held,
    };
}

#[when("the leader of the namespace's shard is killed")]
async fn when_leader_killed(w: &mut KisekiWorld) {
    let leader = leader(w).await;
    assert!(!w.cluster.leases.at.contains(&leader), "node-{leader}");
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.kill_node(leader).await.expect("killed");
    w.cluster.killed_leader = Some(leader);
}

#[when("the admin splits the namespace's shard")]
async fn when_split(w: &mut KisekiWorld) {
    let shard = w.cluster.name_index_state["fwd_shard_ids"].clone();
    split_shard(w, shard).await;
}

#[when("a client of another server takes the leases when their time is over, writes to the files, and stores that")]
async fn when_second(w: &mut KisekiWorld) {
    let leases = &w.cluster.leases;
    let second = Client::of(w, leases.at[1], leases.ns.unwrap()).await;
    for first in &leases.held {
        let lease = second.take_after(&first.file).await;
        let (was, is) = (first.lease.fencing_token, lease.fencing_token);
        assert!(is > was, "I-NG12: {}: {is} after {was}", first.name);
        let one = Held {
            name: first.name.clone(),
            file: first.file.clone(),
            lease,
        };
        let write = second.write(&one.file, &format!("of the second, under {is}"));
        second.under(&one, write).await.expect("written");
        let stored = second.under(&one, second.fsync(&one.file)).await;
        stored.unwrap_or_else(|why| panic!("{}: {why}", one.name));
    }
}

#[then("nothing that the first client stores or writes is taken, and every server has what the second one wrote")]
async fn then_fenced(w: &mut KisekiWorld) {
    let leases = &w.cluster.leases;
    let ns = leases.ns.unwrap();
    let first = Client::of(w, leases.at[0], ns).await;
    let mut there = Vec::new();
    for one in &leases.held {
        let stored = first.under(one, first.fsync(&one.file)).await;
        let is = current(&stored);
        assert!(is > one.lease.fencing_token, "{}: {is}", one.name);
        let late = first.write(&one.file, "of the first, much later!!!!!");
        // Judged when it is written or when it is stored.
        let late = match first.under(one, late).await {
            Ok(()) => first.under(one, first.fsync(&one.file)).await,
            refused => refused,
        };
        assert_eq!(current(&late), is, "{}", one.name);
        there.push((one, format!("of the second, under {is}")));
    }
    for node in NODES
        .into_iter()
        .filter(|n| w.cluster.killed_leader != Some(*n))
    {
        let client = Client::of(w, node, ns).await;
        for (one, wanted) in &there {
            let read = client.read(&one.file).await.expect("read");
            assert_eq!(&read, wanted, "I-NG12: {} at node-{node}", one.name);
        }
    }
}

/// The same request at the other server while the lease lasts, and when it is given back.
#[then("a lease that is renewed at one server keeps its token, and when it is given back another server gives a greater one")]
async fn then_renewed(w: &mut KisekiWorld) {
    let leases = &w.cluster.leases;
    let ns = leases.ns.unwrap();
    let (one, two) = (
        Client::of(w, leases.at[0], ns).await,
        Client::of(w, leases.at[1], ns).await,
    );
    let file = one.create("renewed").await;
    let Ok(Outcome::Grant(lease)) = one.take(&file, LONG_MS).await else {
        panic!("no lease");
    };
    let renew = np::RenewFileLeaseRequest {
        control: Client::control(),
        namespace_id: Some(ns_id(ns)),
        node: Some(file.clone()),
        lease_id: lease.lease_id.clone(),
        ttl_ms: LONG_MS,
    };
    // Whoever has the lease can say so at any server.
    let renewed = two.rpc.clone().renew_file_lease(renew).await;
    let renewed = renewed.expect("renewed").into_inner().outcome;
    let Some(np::renew_lease_response::Outcome::Grant(renewed)) = renewed else {
        panic!("I-NG10: {renewed:?}");
    };
    assert_eq!(renewed.fencing_token, lease.fencing_token, "I-NG12");
    let told = two.take(&file, LONG_MS).await;
    assert!(matches!(told, Ok(Outcome::Held(_))), "I-NG10: {told:?}");
    let release = np::ReleaseFileLeaseRequest {
        control: Client::control(),
        namespace_id: Some(ns_id(ns)),
        node: Some(file.clone()),
        lease_id: lease.lease_id.clone(),
    };
    let released = one.rpc.clone().release_file_lease(release).await;
    released.expect("released");
    let next = two.take(&file, LONG_MS).await;
    let Ok(Outcome::Grant(next)) = next else {
        panic!("I-NG10: it was given back: {next:?}");
    };
    assert!(next.fencing_token > lease.fencing_token, "I-NG12");
}

/// The bucket is that of [`OWNER`] which there is from the start.
#[when("a client writes to a file under a lease, gives the lease back, and writes once more")]
async fn when_on_record(w: &mut KisekiWorld) {
    let ns = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"default");
    let ns = NamespaceId(ns);
    let client = Client::of(w, 1, ns).await;
    let name = format!("on-record-{}", uuid::Uuid::new_v4().simple());
    let file = client.create(&name).await;
    let lease = client.take_after(&file).await;
    let one = Held { name, file, lease };
    let write = client.write(&one.file, "under a lease");
    client.under(&one, write).await.expect("written");
    let release = np::ReleaseFileLeaseRequest {
        control: Client::control(),
        namespace_id: Some(ns_id(ns)),
        node: Some(one.file.clone()),
        lease_id: one.lease.lease_id.clone(),
    };
    let released = client.rpc.clone().release_file_lease(release).await;
    released.expect("released");
    let next = client.take_after(&one.file).await;
    let mut late = client.write(&one.file, "under none");
    if let Request::Write(write) = &mut late {
        write.stable = true;
    }
    let refused = client.under(&one, late).await;
    assert_eq!(current(&refused), next.fencing_token, "I-NG12");
    w.cluster.leases = Leases {
        ns: Some(ns),
        at: [1, 1],
        held: vec![one],
    };
}

#[then("within 60 seconds the tenant's admin finds the first write on record as done and what came later as failed, both with the token")]
async fn then_on_record(w: &mut KisekiWorld) {
    let token = w.cluster.leases.held[0].lease.fencing_token;
    let until = Instant::now() + PATIENCE;
    loop {
        let trail = trail(w, OWNER).expect("the records");
        let with = trail.records.iter();
        let with = with.filter(|record| !record["fencing_token"].is_null());
        let with = with.map(|r| (r["operation"].clone(), r["outcome"].clone()));
        let mut with: Vec<_> = with.collect();
        with.sort_by_key(|(_, outcome)| outcome.to_string());
        if with
            == [
                ("write".into(), "done".into()),
                ("write".into(), "failed".into()),
            ]
        {
            let of_it = |r: &&serde_json::Value| r["fencing_token"] == token;
            assert_eq!(trail.records.iter().filter(of_it).count(), 2, "I-NG12");
            return;
        }
        assert!(Instant::now() < until, "I-NG12: {with:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
