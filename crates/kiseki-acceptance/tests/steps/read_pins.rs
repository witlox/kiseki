//! Steps for read pins (`I-V4`, ADR-060), through the client library and the shipped
//! servers.

use std::time::{Duration, Instant};

use cucumber::{then, when};
use kiseki_client::native_remote::NativeRemoteGateway;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::ops::{ByPin, GatewayOps as _, ObjectRef};

use super::cluster_harness::ClusterHarness;
use crate::KisekiWorld;

const NODES: [u64; 3] = [1, 2, 3];
/// As old as a node's answer may be without the pin (`I-CS2`), and time to ask.
const CATCHES_UP: Duration = Duration::from_secs(30);

fn cluster(w: &KisekiWorld) -> &ClusterHarness {
    w.cluster.cluster_guard.as_deref().expect("a cluster")
}

fn tenant() -> Requester {
    Requester::unidentified(OrgId(uuid::Uuid::from_u128(1)))
}

fn bucket(w: &KisekiWorld) -> NamespaceId {
    let bucket = w.cluster.bucket.as_ref().expect("a bucket");
    NamespaceId(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_DNS,
        bucket.as_bytes(),
    ))
}

async fn at(w: &KisekiWorld, node: u64) -> NativeRemoteGateway {
    let port = cluster(w).node(node).ports.native_tcp;
    let client = NativeRemoteGateway::connect_plaintext(("127.0.0.1", port), 1).await;
    client.expect("the native port")
}

fn pin(w: &KisekiWorld) -> ByPin {
    let pin = w.cluster.read_pin.expect("a read pin");
    let namespace = bucket(w);
    ByPin { namespace, pin }
}

#[when("a client makes a read pin of the bucket at node-1")]
async fn when_pin(w: &mut KisekiWorld) {
    let client = at(w, 1).await;
    let made = client.make_pin(&tenant(), bucket(w), Some(300_000)).await;
    let made = made.expect("a read pin");
    assert!(made.left_ms > 200_000, "{} ms", made.left_ms);
    w.cluster.read_pin = Some(made.id);
}

#[then("every node serves the object by the pin, and none without it")]
async fn then_by_the_pin(w: &mut KisekiWorld) {
    let (who, by) = (tenant(), pin(w));
    let name = w.cluster.key.clone().expect("a key");
    let id = w.cluster.last_etag.as_ref().expect("an etag");
    let id = uuid::Uuid::parse_str(id.trim_matches('"')).expect("an id");
    let id = CompositionId(id);
    let content = w.cluster.expected_body.as_ref().expect("what was written");
    for node in NODES {
        let client = at(w, node).await;
        for which in [ObjectRef::Name(&name), ObjectRef::Id(id)] {
            let read = client.read_pinned(&who, by, which, (0, u64::MAX));
            let (got, read) = read.await.unwrap_or_else(|why| {
                panic!("I-V4: node-{node} does not serve {which:?} by the pin: {why}")
            });
            assert_eq!(got, id, "I-V4: node-{node}");
            assert!(read.data == *content, "I-V4: node-{node}: other content");
        }
        let listed = client.list_pinned(&tenant(), by, &name).await;
        let listed = listed.expect("a list");
        assert_eq!(listed.len(), 1, "node-{node}: {listed:?}");
        assert_eq!(listed[0].object, id);

        let here = cluster(w).node(node);
        let url = format!(
            "{}/{}/{name}",
            here.s3_base,
            w.cluster.bucket.as_ref().unwrap()
        );
        let until = Instant::now() + CATCHES_UP;
        loop {
            let told = here
                .http
                .get(&url)
                .send()
                .await
                .expect("an answer")
                .status();
            if told.as_u16() == 404 {
                break;
            }
            assert!(
                Instant::now() < until,
                "node-{node} without the pin: {told}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[when("the client releases the pin at node-2")]
async fn when_released(w: &mut KisekiWorld) {
    let released = at(w, 2).await.release_pin(&tenant(), pin(w)).await;
    released.expect("released");
}

/// A node may answer by it for as long as it had it confirmed: 10 seconds.
#[then("within 15 seconds no node answers by the pin")]
async fn then_over(w: &mut KisekiWorld) {
    let (who, by) = (tenant(), pin(w));
    let name = w.cluster.key.clone().expect("a key");
    let until = Instant::now() + Duration::from_secs(15);
    for node in NODES {
        let client = at(w, node).await;
        loop {
            let look = client.attributes_pinned(&who, by, ObjectRef::Name(&name));
            match look.await {
                Err(GatewayError::PreconditionFailed(_)) => break,
                told => assert!(Instant::now() < until, "node-{node}: {told:?}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}
