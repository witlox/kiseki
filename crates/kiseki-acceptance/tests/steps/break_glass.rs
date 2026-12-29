//! D26a: who may crypto-shred a tenant at the keyserver, against a real
//! `kiseki-keyserver` process and certificates of each kind.

use std::sync::Arc;
use std::time::Duration;

use cucumber::{given, then, when};
use kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient;
use kiseki_proto::v1::{
    OrgId as ProtoOrgId, ProposeTenantShredRequest, RespondTenantShredRequest,
    ShredTenantKeysRequest, TenantKeysRequest, TenantShredRequestRef,
};
use tonic::transport::Channel;

use crate::steps::keyserver_fixture::KeyserverFixture;
use crate::KisekiWorld;

/// The tenant id a scenario name stands for.
pub(super) fn tenant_id(name: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes())
}

pub(super) fn keyserver(w: &KisekiWorld) -> Arc<KeyserverFixture> {
    Arc::clone(
        w.kms
            .break_glass_keyserver
            .as_ref()
            .expect("no break-glass keyserver in this scenario"),
    )
}

async fn admin(w: &KisekiWorld, cn: &str) -> TenantKeyStoreServiceClient<Channel> {
    keyserver(w)
        .tenant_store_client(cn, Some("admin"), None)
        .await
        .expect("admin client")
}

/// The tenant's admin (D26a-ii: the tenant SAN plus `OU=tenant-admin`).
async fn tenant(w: &KisekiWorld, name: &str) -> TenantKeyStoreServiceClient<Channel> {
    let uri = format!("spiffe://kiseki/tenant/{}", tenant_id(name));
    keyserver(w)
        .tenant_store_client(&format!("tenant-{name}"), Some("tenant-admin"), Some(&uri))
        .await
        .expect("tenant client")
}

/// One of the tenant's workloads: its SAN, no `OU=tenant-admin`.
async fn workload(w: &KisekiWorld, name: &str) -> TenantKeyStoreServiceClient<Channel> {
    let uri = format!("spiffe://kiseki/tenant/{}", tenant_id(name));
    keyserver(w)
        .tenant_store_client(&format!("workload-{name}"), None, Some(&uri))
        .await
        .expect("workload client")
}

/// The keyserver of these scenarios has no storage node to ask what has to be
/// retained, so all who agree to a shred say that it goes without (ADR-010 §4).
/// `shred_retention.rs` has the scenario with nodes to ask.
fn request(w: &KisekiWorld) -> TenantShredRequestRef {
    TenantShredRequestRef {
        force_without_hold_check: true,
        request_id: w
            .kms
            .break_glass_request
            .expect("no break-glass request proposed"),
    }
}

fn keys_req(name: &str) -> TenantKeysRequest {
    TenantKeysRequest {
        tenant_id: Some(ProtoOrgId {
            value: tenant_id(name).to_string(),
        }),
    }
}

/// Whether the keyserver reports `name`'s keys shredded (a storage node's
/// fetch answers `FAILED_PRECONDITION`).
pub(super) async fn shredded(w: &KisekiWorld, name: &str) -> bool {
    let ks = keyserver(w);
    let mut node = ks
        .tenant_store_client(
            "kiseki-node-1",
            None,
            Some("spiffe://cluster/fabric/node-1"),
        )
        .await
        .expect("node client");
    match node.fetch_tenant_keys(keys_req(name)).await {
        Ok(_) => false,
        Err(s) if s.code() == tonic::Code::FailedPrecondition => true,
        Err(s) => panic!("FetchTenantKeys for {name}: {s:?}"),
    }
}

#[given(
    regex = r"^a keyserver with a (\d+) second break-glass window holding keys for tenants (\S+), (\S+) and (\S+)$"
)]
async fn given_break_glass_keyserver(
    w: &mut KisekiWorld,
    secs: u64,
    a: String,
    b: String,
    c: String,
) {
    let ks = KeyserverFixture::start_with_shred_window(secs)
        .await
        .expect("start keyserver");
    let ks = Arc::new(ks);
    w.kms.break_glass_keyserver = Some(Arc::clone(&ks));
    w.kms.break_glass_window_secs = secs;
    let mut node = ks
        .tenant_store_client(
            "kiseki-node-1",
            None,
            Some("spiffe://cluster/fabric/node-1"),
        )
        .await
        .expect("node client");
    for name in [a, b, c] {
        node.ensure_tenant_keys(keys_req(&name))
            .await
            .unwrap_or_else(|e| panic!("EnsureTenantKeys for {name}: {e:?}"));
    }
}

#[then(
    regex = r"^no storage node, cluster admin, other tenant or workload of the tenant can shred tenant (\S+)$"
)]
async fn then_only_the_tenant_shreds(w: &mut KisekiWorld, name: String) {
    let ks = keyserver(w);
    let callers = [
        (
            "a storage node",
            ks.tenant_store_client(
                "kiseki-node-1",
                None,
                Some("spiffe://cluster/fabric/node-1"),
            )
            .await
            .expect("node client"),
        ),
        ("a cluster admin", admin(w, "alice").await),
        ("another tenant", tenant(w, &format!("{name}-other")).await),
        ("the tenant's own workload", workload(w, &name).await),
    ];
    for (who, mut c) in callers {
        let err = c
            .shred_tenant_keys(ShredTenantKeysRequest {
                tenant_id: keys_req(&name).tenant_id,
                force_without_hold_check: true,
                reason: "closed".to_owned(),
            })
            .await
            .expect_err("shred admitted");
        assert_eq!(
            err.code(),
            tonic::Code::PermissionDenied,
            "{who} could shred tenant {name}: {err:?}"
        );
    }
    assert!(!shredded(w, &name).await, "tenant {name} was shredded");
}

#[when(
    regex = r#"^cluster admin "([^"]+)" proposes a break-glass shred of tenant (\S+) because "([^"]+)"$"#
)]
async fn when_admin_proposes(w: &mut KisekiWorld, cn: String, name: String, reason: String) {
    let resp = admin(w, &cn)
        .await
        .propose_tenant_shred(ProposeTenantShredRequest {
            tenant_id: keys_req(&name).tenant_id,
            reason,
            force_without_hold_check: true,
        })
        .await
        .expect("ProposeTenantShred")
        .into_inner();
    assert_eq!(resp.window_seconds, w.kms.break_glass_window_secs);
    w.kms.break_glass_request = Some(resp.request_id);
}

#[when(regex = r#"^cluster admin "([^"]+)" approves the break-glass shred$"#)]
async fn when_admin_approves(w: &mut KisekiWorld, cn: String) {
    admin(w, &cn)
        .await
        .approve_tenant_shred(request(w))
        .await
        .expect("ApproveTenantShred");
}

#[then(
    regex = r#"^(?:its proposer|cluster admin) "([^"]+)" cannot approve the break-glass shred$"#
)]
async fn then_admin_cannot_approve(w: &mut KisekiWorld, cn: String) {
    let err = admin(w, &cn)
        .await
        .approve_tenant_shred(request(w))
        .await
        .expect_err("approval admitted");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
}

#[when(regex = r"^tenant (\S+) (acknowledges|objects to) the break-glass shred$")]
async fn when_tenant_responds(w: &mut KisekiWorld, name: String, answer: String) {
    tenant(w, &name)
        .await
        .respond_tenant_shred(RespondTenantShredRequest {
            request_id: request(w).request_id,
            acknowledge: answer == "acknowledges",
            force_without_hold_check: true,
        })
        .await
        .expect("RespondTenantShred");
}

#[when("the break-glass window has passed")]
async fn when_window_passed(w: &mut KisekiWorld) {
    tokio::time::sleep(Duration::from_millis(
        w.kms.break_glass_window_secs * 1000 + 300,
    ))
    .await;
}

#[then("the break-glass shred cannot run")]
async fn then_cannot_run(w: &mut KisekiWorld) {
    let err = admin(w, "alice")
        .await
        .execute_tenant_shred(request(w))
        .await
        .expect_err("break-glass shred ran");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
}

#[then(regex = r"^the break-glass shred runs (as a force override|acknowledged)$")]
async fn then_runs(w: &mut KisekiWorld, how: String) {
    let ran = admin(w, "alice")
        .await
        .execute_tenant_shred(request(w))
        .await
        .expect("ExecuteTenantShred")
        .into_inner();
    assert_eq!(ran.acknowledged, how == "acknowledged", "ran {how}?");
}

#[then(regex = r"^tenant (\S+)'s keys are gone$")]
async fn then_keys_gone(w: &mut KisekiWorld, name: String) {
    assert!(shredded(w, &name).await, "tenant {name} still has keys");
}

#[then(regex = r"^tenant (\S+) still has its keys$")]
async fn then_keys_kept(w: &mut KisekiWorld, name: String) {
    assert!(!shredded(w, &name).await, "tenant {name} was shredded");
}

// --- D26a through the operator CLI (`kiseki-admin keys break-glass`) ---

fn run_cli(w: &mut KisekiWorld, cn: &str, spiffe: Option<&str>, args: &[String]) {
    run_keys(w, cn, spiffe, &[&["break-glass".to_owned()], args].concat());
}

/// Run `kiseki-admin --json keys <args>` as `cn` (an admin when `spiffe` is
/// `None`, else the tenant that SAN names) and keep its JSON.
fn run_keys(w: &mut KisekiWorld, cn: &str, spiffe: Option<&str>, args: &[String]) {
    let said = ask_keys(w, cn, spiffe, args)
        .unwrap_or_else(|e| panic!("kiseki-admin keys {args:?} failed: {e}"));
    w.kms.break_glass_cli_output = Some(said);
}

/// What `kiseki-admin --json keys <args>` says as `cn`, or why it failed.
pub(super) fn ask_keys(
    w: &KisekiWorld,
    cn: &str,
    spiffe: Option<&str>,
    args: &[String],
) -> Result<serde_json::Value, String> {
    let ks = keyserver(w);
    // An admin when `spiffe` is `None`, else the tenant's admin (D26a-ii).
    let ou = if spiffe.is_none() {
        "admin"
    } else {
        "tenant-admin"
    };
    let (ca, cert, key) = ks.write_client_cert(cn, Some(ou), spiffe);
    let bin = crate::steps::keyserver_fixture::find_admin_binary().expect("kiseki-admin");
    let out = std::process::Command::new(&bin)
        .env_clear()
        .arg("--json")
        .arg("keys")
        .args(args)
        .args(["--keyserver", ks.addr()])
        .arg("--ca")
        .arg(&ca)
        .arg("--cert")
        .arg(&cert)
        .arg("--key")
        .arg(&key)
        .output()
        .expect("run kiseki-admin");
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{}: {stdout}{stderr}", out.status));
    }
    serde_json::from_str(stdout.trim()).map_err(|e| format!("no JSON ({e}): {stdout}"))
}

/// Nobody to ask what has to be retained: see [`request`].
const UNCHECKED: &str = "--without-hold-check";

fn request_arg(w: &KisekiWorld) -> String {
    request(w).request_id.to_string()
}

#[when(
    regex = r#"^cluster admin "([^"]+)" proposes a break-glass shred of tenant (\S+) because "([^"]+)" with kiseki-admin$"#
)]
async fn when_admin_proposes_cli(w: &mut KisekiWorld, cn: String, name: String, reason: String) {
    let args = [
        "propose".to_owned(),
        tenant_id(&name).to_string(),
        "--reason".to_owned(),
        reason,
        UNCHECKED.to_owned(),
    ];
    run_cli(w, &cn, None, &args);
    let out = w.kms.break_glass_cli_output.clone().unwrap();
    assert_eq!(
        out["window_seconds"].as_u64(),
        Some(w.kms.break_glass_window_secs),
        "{out}"
    );
    w.kms.break_glass_request = out["request_id"].as_u64();
}

#[when(regex = r#"^cluster admin "([^"]+)" approves the break-glass shred with kiseki-admin$"#)]
async fn when_admin_approves_cli(w: &mut KisekiWorld, cn: String) {
    let args = ["approve".to_owned(), request_arg(w), UNCHECKED.to_owned()];
    run_cli(w, &cn, None, &args);
}

#[when(regex = r"^tenant (\S+) (acknowledges|objects to) the break-glass shred with kiseki-admin$")]
async fn when_tenant_responds_cli(w: &mut KisekiWorld, name: String, answer: String) {
    let flag = if answer == "acknowledges" {
        "--acknowledge"
    } else {
        "--object"
    };
    let args = ["respond", &request_arg(w), flag, UNCHECKED].map(str::to_owned);
    let uri = format!("spiffe://kiseki/tenant/{}", tenant_id(&name));
    run_cli(w, &format!("tenant-{name}"), Some(&uri), &args);
}

#[when(regex = r#"^cluster admin "([^"]+)" executes the break-glass shred with kiseki-admin$"#)]
async fn when_admin_executes_cli(w: &mut KisekiWorld, cn: String) {
    let args = ["execute".to_owned(), request_arg(w), "--yes".to_owned()];
    run_cli(w, &cn, None, &args);
}

#[then(
    regex = r"^kiseki-admin reports the break-glass shred ran (as a force override|acknowledged)$"
)]
async fn then_cli_reports_ran(w: &mut KisekiWorld, how: String) {
    let out = w.kms.break_glass_cli_output.clone().expect("no CLI output");
    assert_eq!(
        out["acknowledged"].as_bool(),
        Some(how == "acknowledged"),
        "{out}"
    );
}

// --- I-A7: key operations recorded in the storage cluster's audit log -----

#[given("a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled")]
async fn given_mtls_xread_cluster(w: &mut KisekiWorld) {
    let arc = crate::steps::cluster_harness::acquire_cluster_3_mtls_audit_xread()
        .await
        .expect("3-node mTLS cluster with audit cross-reads");
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

#[given(
    regex = r"^a keyserver recording in that cluster's audit log and holding keys for tenant (\S+)$"
)]
async fn given_recording_keyserver(w: &mut KisekiWorld, name: String) {
    let ks = {
        let g = w.cluster.cluster_guard.as_ref().expect("no cluster");
        let certs = g.mtls_certs().expect("an mTLS cluster");
        let addrs: Vec<String> = g
            .nodes()
            .map(|n| format!("127.0.0.1:{}", n.ports.grpc_data))
            .collect();
        let cert = certs.mint_cert_with_raw_san("ks-audit", "spiffe://cluster/keyserver/ks-audit");
        KeyserverFixture::start_recording_at(&addrs, certs.ca_path(), &cert)
            .await
            .expect("start the recording keyserver")
    };
    w.kms.break_glass_keyserver = Some(Arc::new(ks));
    let mut node = keyserver(w)
        .tenant_store_client(
            "kiseki-node-1",
            None,
            Some("spiffe://cluster/fabric/node-1"),
        )
        .await
        .expect("node client");
    node.ensure_tenant_keys(keys_req(&name))
        .await
        .expect("ensure tenant keys");
    // The cluster knows a tenant by its namespaces. This one has no tag.
    let namespace = serde_json::json!({
        "namespace_id": uuid::Uuid::new_v5(&tenant_id(&name), b"untagged").to_string(),
        "tenant_id": tenant_id(&name).to_string(),
        "shards": 1,
    });
    crate::steps::multi_node::post_to_control_leader(w, "admin/topology/namespaces", &namespace)
        .await;
}

#[when(regex = r"^tenant (\S+)'s admin crypto-shreds the tenant with kiseki-admin$")]
async fn when_tenant_shreds(w: &mut KisekiWorld, name: String) {
    let id = tenant_id(&name).to_string();
    let uri = format!("spiffe://kiseki/tenant/{id}");
    let args = ["shred".to_owned(), id, "--yes".to_owned()];
    run_keys(w, &format!("tenant-{name}"), Some(&uri), &args);
    assert!(shredded(w, &name).await, "the keys are still delivered");
}

#[when("a cluster admin rotates the system key with kiseki-admin")]
async fn when_keyserver_rotates(w: &mut KisekiWorld) {
    w.kms.rotated_epoch = Some(keyserver(w).rotate_system_key().await.expect("rotate"));
}

/// The sequence of the record described exactly by `description`, which must
/// name `actor`.
fn key_record(events: &[serde_json::Value], description: &str, actor: &str) -> Option<u64> {
    let mut found = events
        .iter()
        .filter(|e| e.get("description").and_then(serde_json::Value::as_str) == Some(description));
    let event = found.next()?;
    let by = event.get("actor").and_then(serde_json::Value::as_str);
    assert!(by.is_some_and(|a| a.contains(actor)), "{actor}: {event}");
    let seq = event.get("sequence")?.as_u64();
    assert!(found.next().is_none(), "recorded twice: {description}");
    seq
}

#[then(
    regex = r"^every node's audit log records the shred in tenant (\S+)'s trail and the rotation in the system trail, each requested and then applied$"
)]
async fn then_key_operations_recorded(w: &mut KisekiWorld, name: String) {
    use crate::steps::multi_node_admin::{audit_events_on_node, tenant_audit_events_on_node};
    let tenant = tenant_id(&name).to_string();
    let epoch = w.kms.rotated_epoch.expect("no rotation");
    let shred = "crypto-shred by the tenant";
    let rotate = "rotate the system key (\"quarterly rotation\")";
    let g = w.cluster.cluster_guard.as_ref().expect("no cluster");
    for node in g.nodes() {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let of_tenant = tenant_audit_events_on_node(node, &tenant).await;
            let of_system = audit_events_on_node(node).await;
            let pairs = [
                (&of_tenant, shred, "applied".to_owned(), "tenant admin"),
                (
                    &of_system,
                    rotate,
                    format!("applied, epoch {epoch}"),
                    "CN=ops",
                ),
            ]
            .map(|(events, what, applied, actor)| {
                (
                    key_record(events, &format!("requested: {what}"), actor),
                    key_record(events, &format!("{applied}: {what}"), actor),
                )
            });
            if pairs
                .iter()
                .all(|(r, a)| matches!((r, a), (Some(r), Some(a)) if r < a))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "I-A7: node-{}: (requested, applied) for the shred and the rotation are {pairs:?}\n\
                 tenant trail: {of_tenant:?}\nsystem trail: {of_system:?}",
                node.node_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
