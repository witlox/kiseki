//! I-CC9, ADR-031 §12: what a client may keep of what it reads, by what the admins set with
//! `kiseki-admin` and by the tags of the bucket, on real servers.

use std::time::{Duration, Instant};

use cucumber::{then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1::native as np;
use np::gateway_data_service_client::GatewayDataServiceClient;
use np::MayKeep;
use tonic::transport::Channel;

use super::multi_node::cluster;
use super::multi_node_admin::tenant_audit_events;
use super::native_gateway::{ctrl, dial_node, ns_id};
use super::s3_keys::{admin, admin_with};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const NODES: [u64; 3] = [1, 2, 3];

/// A client of the tenant that asks one node.
struct Asks {
    rpc: GatewayDataServiceClient<Channel>,
    tenant: OrgId,
}

impl Asks {
    async fn of(w: &KisekiWorld, node: u64) -> Self {
        let tenant = OrgId(w.compressing.tenant);
        let cluster = cluster(w);
        let certs = cluster.mtls_certs().expect("an mTLS cluster");
        let cert = certs.mint_kiseki_tenant_cert(&tenant.0.to_string());
        let channel = dial_node(cluster, node, &cert.cert_pem, &cert.key_pem).await;
        Self {
            rpc: GatewayDataServiceClient::new(channel.expect("a connection")),
            tenant,
        }
    }

    async fn policy(&mut self, bucket: &str) -> np::GetCachePolicyResponse {
        let tenant = self.tenant.0.to_string();
        let ask = np::GetCachePolicyRequest {
            tenant_id: Some(kiseki_proto::v1::OrgId { value: tenant }),
            namespace_id: Some(ns_id(namespace(bucket))),
        };
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.rpc.get_cache_policy(ask.clone()).await {
                Ok(policy) => return policy.into_inner(),
                Err(why) if Instant::now() < deadline => {
                    assert_eq!(why.code(), tonic::Code::Unavailable, "{why}");
                }
                Err(why) => panic!("{why}"),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// A strict one of the first ten bytes, with the file's name looked up before.
    async fn read(&mut self, bucket: &str, name: &str) -> np::ReadVersionResponse {
        let control = || Some(ctrl(self.tenant, None, ""));
        let ns = || Some(ns_id(namespace(bucket)));
        let look = np::PathLookupRequest {
            control: control(),
            namespace_id: ns(),
            parent: Some(np::Node {
                kind: np::NodeKind::Root.into(),
                id: vec![],
            }),
            name: name.into(),
        };
        let read = np::ReadVersionRequest {
            control: control(),
            namespace_id: ns(),
            length: 10,
            strict: true,
            ..np::ReadVersionRequest::default()
        };
        let found = self.rpc.path_lookup(look).await.expect("found");
        let attr = found.into_inner().attr.expect("attributes");
        let node = attr.node;
        let read = np::ReadVersionRequest { node, ..read };
        let read = self.rpc.read_version(read).await.expect("read");
        let read = read.into_inner();
        assert_eq!(read.version, Some(attr.version));
        assert_eq!(read.data.len(), 10);
        read
    }
}

fn namespace(bucket: &str) -> NamespaceId {
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes());
    NamespaceId(id)
}

/// Waits until every node says so of the bucket without the tag: each hears of a change a moment
/// after the leader.
async fn each_node_says(
    w: &KisekiWorld,
    what: &str,
    says: fn(&np::GetCachePolicyResponse) -> bool,
) {
    let deadline = Instant::now() + PATIENCE;
    for node in NODES {
        let mut asks = Asks::of(w, node).await;
        loop {
            let policy = asks.policy(&w.compressing.plain).await;
            if says(&policy) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "node-{node}: not {what}: {policy:?}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[then("every node lets a client keep what it reads in the bucket without the tag, and nothing of the other")]
async fn then_by_the_tag(w: &mut KisekiWorld) {
    each_node_says(w, "the defaults", |policy| {
        let most = (policy.max_bytes, policy.metadata_ttl_ms);
        policy.may_keep() == MayKeep::Yes && most == (10 << 30, 5000) && !policy.staging
    })
    .await;
    let made = w.compressing.clone();
    for node in NODES {
        let mut asks = Asks::of(w, node).await;
        let policy = asks.policy(&made.hipaa).await;
        assert_eq!(policy.may_keep(), MayKeep::No, "node-{node}");
        for (bucket, name) in &made.stored {
            let read = asks.read(bucket, name).await;
            let wanted = if *bucket == made.plain {
                MayKeep::Yes
            } else {
                MayKeep::No
            };
            assert_eq!(read.may_keep(), wanted, "node-{node}, {name}");
        }
    }
}

#[when(
    "the tenant's admin allows a cache of 5 GiB with kiseki-admin, and the cluster's one of 7 GiB"
)]
async fn when_set(w: &mut KisekiWorld) {
    let tenant = w.compressing.tenant.to_string();
    by_the_cluster(w, "max-bytes=7G");
    admin(w, &tenant, 1, &["cache", "set", "max-bytes=5G"]).expect("cache set");
    let more = admin(w, &tenant, 1, &["cache", "set", "max-bytes=8G"]).expect_err("above");
    assert!(more.contains("exceeds_cluster_ceiling"), "{more}");
    let others = ["cache", "set", "max-bytes=9G", "--cluster"];
    let others = admin(w, &tenant, 1, &others).expect_err("the cluster's");
    assert!(others.contains("cluster admin"), "{others}");
    let shown = admin(w, &tenant, 2, &["cache", "show"]).expect("cache show");
    let most = (5_u64 << 30).to_string();
    assert_eq!(shown["set"]["max-bytes"], most.as_str());
    assert_eq!(shown["in_force"]["max-bytes"], most.as_str());
}

fn by_the_cluster(w: &KisekiWorld, set: &str) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops");
    admin_with(w, &ops, 0, &["cache", "set", set, "--cluster"]).expect("cache set --cluster");
}

#[then("every node tells the client 5 GiB")]
async fn then_told(w: &mut KisekiWorld) {
    each_node_says(w, "5 GiB", |policy| policy.max_bytes == 5 << 30).await;
}

/// The cluster is shared with other scenarios, so the setting goes at the end.
#[then("once a cluster admin turns caches off, every node tells it to keep nothing, until that is taken back")]
async fn then_off(w: &mut KisekiWorld) {
    by_the_cluster(w, "enabled=off");
    each_node_says(w, "off", |policy| {
        !policy.enabled && policy.may_keep() == MayKeep::No
    })
    .await;
    by_the_cluster(w, "enabled=default");
    by_the_cluster(w, "max-bytes=default");
    each_node_says(w, "on again", |policy| policy.may_keep() == MayKeep::Yes).await;
}

#[then("the tenant's audit trail says what its admin set")]
async fn then_audited(w: &mut KisekiWorld) {
    let tenant = w.compressing.tenant.to_string();
    let wanted = "SetCachePolicy of the tenant, at most 5368709120 bytes for a mount: applied";
    let deadline = Instant::now() + PATIENCE;
    loop {
        let events = tenant_audit_events(cluster(w).node(2), &tenant).await;
        if events
            .iter()
            .any(|event| event.to_string().contains(wanted))
        {
            break;
        }
        assert!(Instant::now() < deadline, "{events:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
