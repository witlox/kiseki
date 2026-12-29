#![allow(clippy::expect_used)]
//! ADR-050: a data device leaves a node.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
use tonic::transport::Channel;

use super::lost_disk::until_ok;
use crate::KisekiWorld;

/// What this scenario knows of its device.
const DEVICE: &str = "disk_out_device";
const PATH: &str = "disk_out_path";
const OBJECTS: &str = "disk_out_objects";

fn cluster(w: &mut KisekiWorld) -> &mut super::cluster_harness::ClusterHarness {
    w.cluster.cluster_guard.as_mut().expect("no cluster")
}

fn known(w: &KisekiWorld, what: &str) -> String {
    w.cluster.name_index_state[what].clone()
}

fn content(name: &str) -> Vec<u8> {
    format!("{name};")
        .into_bytes()
        .repeat((1 << 20) / (name.len() + 1))
}

async fn admin(w: &mut KisekiWorld, node: u64) -> StorageAdminServiceClient<Channel> {
    let url = format!("http://127.0.0.1:{}", cluster(w).node(node).ports.grpc_data);
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        match StorageAdminServiceClient::connect(url.clone()).await {
            Ok(client) => return client,
            Err(e) => assert!(Instant::now() < until, "node-{node}: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn devices(w: &mut KisekiWorld, node: u64) -> Vec<pb::DeviceInfo> {
    let mut admin = admin(w, node).await;
    let listed = admin.list_devices(pb::ListDevicesRequest::default()).await;
    let mut told = Vec::new();
    for device in listed.expect("list the devices").into_inner().devices {
        let device_id = device.device_id;
        let ask = pb::GetDeviceRequest { device_id };
        told.push(admin.get_device(ask).await.expect("a device").into_inner());
    }
    told
}

/// Picks the one with more on it, and keeps it for the later steps.
async fn fuller(w: &mut KisekiWorld, node: u64) -> pb::DeviceInfo {
    let all = devices(w, node).await;
    assert_eq!(all.len(), 2, "{all:?}");
    let device = all.into_iter().max_by_key(|d| d.records).expect("a device");
    assert!(device.records > 0, "nothing is on it: {device:?}");
    assert_eq!(device.state, "healthy");
    let state = &mut w.cluster.name_index_state;
    state.insert(DEVICE.into(), device.device_id.clone());
    state.insert(PATH.into(), device.path.clone());
    device
}

async fn evacuate(w: &mut KisekiWorld, node: u64, throughput_mb_s: u64) {
    let device_id = known(w, DEVICE);
    let ask = pb::EvacuateDeviceRequest {
        device_id,
        throughput_mb_s,
    };
    let begun = admin(w, node).await.evacuate_device(ask).await;
    begun.expect("the evacuation begins");
}

async fn take_out(
    w: &mut KisekiWorld,
    node: u64,
) -> Result<pb::RemoveDeviceResponse, tonic::Status> {
    let device_id = known(w, DEVICE);
    let ask = pb::RemoveDeviceRequest { device_id };
    let taken = admin(w, node).await.remove_device(ask).await;
    taken.map(tonic::Response::into_inner)
}

/// Writes `names` through node-1, one after the other.
fn writes(w: &mut KisekiWorld, names: Vec<String>) -> tokio::task::JoinHandle<()> {
    let base = cluster(w).node(1).s3_base.clone();
    w.cluster
        .name_index_state
        .entry(OBJECTS.into())
        .or_default()
        .push_str(&names.iter().map(|n| format!("{n},")).collect::<String>());
    tokio::spawn(async move {
        let http = reqwest::Client::new();
        for name in names {
            let url = format!("{base}/default/{name}");
            until_ok(&name, || http.put(&url).body(content(&name))).await;
        }
    })
}

fn new_names(count: usize) -> Vec<String> {
    let run = uuid::Uuid::new_v4().simple().to_string();
    (0..count).map(|i| format!("disk-{run}-{i}")).collect()
}

#[given("a 3-node kiseki cluster whose nodes have two data devices each")]
async fn given_two_disks(w: &mut KisekiWorld) {
    let cluster = super::cluster_harness::acquire_cluster_3_two_disks().await;
    let cluster = cluster.expect("failed to start the cluster with two disks");
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[given(regex = r"^a client has written (\d+) objects of 1 MB$")]
async fn given_objects(w: &mut KisekiWorld, count: usize) {
    writes(w, new_names(count)).await.expect("the writes");
}

#[then(regex = r"^node-(\d+) does not let the fuller one of its data devices be taken out$")]
async fn then_refused(w: &mut KisekiWorld, node: u64) {
    fuller(w, node).await;
    let refused = take_out(w, node).await.expect_err("it is full of data");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert!(refused.message().contains("evacuate it first"), "{refused}");
}

#[when(
    regex = r"^that device is evacuated while the client writes (\d+) more, and node-(\d+) is killed and started meanwhile$"
)]
async fn when_evacuated(w: &mut KisekiWorld, more: usize, node: u64) {
    let writer = writes(w, new_names(more));
    // So slow that it is not done when the node is killed.
    evacuate(w, node, 1).await;
    cluster(w).kill_node(node).await.expect("kill the node");
    cluster(w).restart_node(node).await.expect("start the node");
    writer.await.expect("the writes go on");
}

#[then(regex = r"^node-(\d+) gives the device up within (\d+) seconds, and lets it be taken out$")]
async fn then_given_up(w: &mut KisekiWorld, node: u64, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    let device = known(w, DEVICE);
    loop {
        let all = devices(w, node).await;
        let it = all.into_iter().find(|d| d.device_id == device);
        let it = it.expect("the node still knows it");
        if it.state == "removed" {
            break;
        }
        assert_eq!(it.state, "evacuating");
        assert!(Instant::now() < until, "{it:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let taken = take_out(w, node).await.expect("nothing is on it");
    assert_eq!(taken.path, known(w, PATH));
}

#[when(regex = r"^the device is gone, and node-(\d+) is started again$")]
async fn when_gone(w: &mut KisekiWorld, node: u64) {
    std::fs::remove_file(known(w, PATH)).expect("the disk");
    cluster(w).kill_node(node).await.expect("kill the node");
    cluster(w).restart_node(node).await.expect("start the node");
}

#[when(regex = r"^the fuller one of node-(\d+)'s data devices dies, and is evacuated$")]
async fn when_dies(w: &mut KisekiWorld, node: u64) {
    fuller(w, node).await;
    when_gone(w, node).await;
    let device = known(w, DEVICE);
    let all = devices(w, node).await;
    let it = all.iter().find(|d| d.device_id == device);
    assert_eq!(it.map(|d| d.state.as_str()), Some("failed"), "{all:?}");
    evacuate(w, node, 0).await;
}

#[then(regex = r"^node-(\d+) has as many chunks as node-1, and gives back every object$")]
async fn then_all_there(w: &mut KisekiWorld, node: u64) {
    let until = Instant::now() + Duration::from_secs(30);
    let count = |all: &[pb::DeviceInfo]| all.iter().map(|d| d.records).sum::<u64>();
    // What was written while the node was away comes with the next scrub, every ten minutes.
    let scrub = pb::TriggerScrubRequest::default();
    let begun = admin(w, 1).await.trigger_scrub(scrub).await;
    begun.expect("a scrub begins");
    loop {
        let (first, this) = (devices(w, 1).await, devices(w, node).await);
        if count(&first) == count(&this) {
            break;
        }
        assert!(Instant::now() < until, "{first:?} and {this:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let base = cluster(w).node(node).s3_base.clone();
    let http = reqwest::Client::new();
    for name in known(w, OBJECTS).split_terminator(',') {
        let url = format!("{base}/default/{name}");
        let got = until_ok(name, || http.get(&url)).await;
        assert!(got == content(name), "{name} is another one");
    }
}

#[then("the audit log has each step of the device")]
async fn then_steps_audited(w: &mut KisekiWorld) {
    let device = known(w, DEVICE);
    let steps = [
        "to be taken out of the machine: refused",
        "Healthy -> Evacuating: requested",
        "Healthy -> Evacuating: applied",
        "Evacuating -> Removed (nothing is on it): requested",
        "Evacuating -> Removed (nothing is on it): applied",
        "to be taken out of the machine: applied",
    ];
    let steps = steps.map(|step| format!("device {device}: {step}"));
    super::multi_node_admin::assert_lifecycle_audited(w, &steps).await;
}

#[then("the audit log says that the device is not there")]
async fn then_missing_audited(w: &mut KisekiWorld) {
    let line = format!("device {} of node 3 is not there", known(w, DEVICE));
    super::multi_node_admin::assert_lifecycle_audited(w, std::slice::from_ref(&line)).await;
}
