//! ADR-010 §3 (I-K5): what has to be retained and is under no hold keeps a
//! tenant's keys, against a real keyserver that asks a real cluster.

use std::time::Duration;

use cucumber::{given, then, when};

use crate::steps::break_glass::{ask_keys, shredded, tenant_id};
use crate::steps::multi_node::post_to_control_leader;
use crate::steps::multi_node_admin::tenant_audit_events_on_node;
use crate::steps::s3_keys::admin_with;
use crate::KisekiWorld;

const HOLD: &str = "bdd-shred-hold";

/// The one namespace of tenant `name`.
fn namespace_of(name: &str) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, name.as_bytes()).to_string()
}

/// `kiseki-admin keys <args>` as the admin of tenant `name`.
fn as_tenant(w: &KisekiWorld, name: &str, args: &[&str]) -> Result<serde_json::Value, String> {
    let uri = format!("spiffe://kiseki/tenant/{}", tenant_id(name));
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    ask_keys(w, &format!("tenant-{name}"), Some(&uri), &args)
}

/// `kiseki-admin keys break-glass <args>` as cluster admin `cn`.
fn as_admin(w: &KisekiWorld, cn: &str, args: &[&str]) -> Result<serde_json::Value, String> {
    let args = [&["break-glass"], args].concat();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    ask_keys(w, cn, None, &args)
}

fn is_about(refusal: &str, name: &str) {
    let namespace = namespace_of(name);
    assert!(
        refusal.contains("under no hold") && refusal.contains(&namespace),
        "ADR-010: refused, but not for namespace {namespace}: {refusal}"
    );
}

#[given(regex = r"^tenant (\S+) has a namespace with a (HIPAA|GDPR) tag$")]
async fn given_tagged(w: &mut KisekiWorld, name: String, tag: String) {
    let create = serde_json::json!({
        "namespace_id": namespace_of(&name),
        "tenant_id": tenant_id(&name).to_string(),
        "shards": 1,
        "compliance_tags": [tag.to_lowercase()],
    });
    post_to_control_leader(w, "admin/topology/namespaces", &create).await;
}

#[then(regex = r"^tenant (\S+)'s admin cannot shred it, because the namespace is under no hold$")]
async fn then_refused(w: &mut KisekiWorld, name: String) {
    let id = tenant_id(&name).to_string();
    let refusal = as_tenant(w, &name, &["shred", &id, "--yes"]).expect_err("shredded");
    is_about(&refusal, &name);
    assert!(
        !shredded(w, &name).await,
        "refused, and shredded all the same"
    );
}

/// `kiseki-admin retention-hold <args>` as a cluster admin.
fn hold(w: &KisekiWorld, args: &[&str]) {
    let g = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let certs = g.mtls_certs().expect("an mTLS cluster");
    let args = [&["retention-hold"], args].concat();
    admin_with(w, &certs.mint_admin_cert("ops-hold"), 0, &args).expect("retention-hold");
}

#[when(regex = r"^a cluster admin sets a retention hold on tenant (\S+)'s namespace$")]
async fn when_held(w: &mut KisekiWorld, name: String) {
    let on = namespace_of(&name);
    hold(w, &["set", HOLD, "bucket", &on, "--reason", "bdd"]);
}

#[then(regex = r"^tenant (\S+)'s admin shreds it, and the hold is released again$")]
async fn then_shreds(w: &mut KisekiWorld, name: String) {
    let id = tenant_id(&name).to_string();
    let done = as_tenant(w, &name, &["shred", &id, "--yes"]);
    // The cluster is shared: no hold may stay behind.
    hold(w, &["release", HOLD]);
    done.expect("a tenant whose namespace is held may be shredded");
    assert!(shredded(w, &name).await, "the keys are still delivered");
}

#[then(regex = r"^a break-glass shred of tenant (\S+) that the tenant acknowledges cannot run$")]
async fn then_break_glass_refused(w: &mut KisekiWorld, name: String) {
    let id = tenant_id(&name).to_string();
    let made = as_admin(w, "alice", &["propose", &id, "--reason", "offboarding"]);
    let made = made.expect("propose");
    // Whoever proposes it hears so at once, not when the window has passed.
    is_about(made["would_refuse"].as_str().unwrap_or(""), &name);
    let request = made["request_id"].to_string();
    let answer = ["break-glass", "respond", &request, "--acknowledge"];
    as_tenant(w, &name, &answer).expect("acknowledge");
    let refusal = as_admin(w, "alice", &["execute", &request, "--yes"]).expect_err("it ran");
    is_about(&refusal, &name);
    assert!(
        !shredded(w, &name).await,
        "refused, and shredded all the same"
    );
}

#[when(regex = r"^a break-glass shred of tenant (\S+) is proposed without the hold check$")]
async fn when_proposed_unchecked(w: &mut KisekiWorld, name: String) {
    let id = tenant_id(&name).to_string();
    let args = [
        "propose",
        &id,
        "--reason",
        "court order",
        "--without-hold-check",
    ];
    let made = as_admin(w, "alice", &args).expect("propose");
    w.kms.break_glass_request = made["request_id"].as_u64();
}

#[then(
    regex = r"^it runs once tenant (\S+) acknowledges that too, and the tenant's trail says so$"
)]
async fn then_runs_unchecked(w: &mut KisekiWorld, name: String) {
    let request = w.kms.break_glass_request.expect("proposed").to_string();
    let plain = ["break-glass", "respond", &request, "--acknowledge"];
    let refusal = as_tenant(w, &name, &plain).expect_err("agreed to what it did not say");
    assert!(refusal.contains("say so too"), "{refusal}");
    let knowing = [&plain[..], &["--without-hold-check"]].concat();
    as_tenant(w, &name, &knowing).expect("acknowledge");
    as_admin(w, "alice", &["execute", &request, "--yes"]).expect("execute");
    assert!(shredded(w, &name).await, "the keys are still delivered");

    let tenant = tenant_id(&name).to_string();
    let run = format!(
        "requested: run break-glass crypto-shred request {request}, without the check for \
         retention holds (\"court order\")"
    );
    in_the_trail(w, &tenant, &run).await;
}

#[then(
    regex = r"^tenant (\S+)'s admin shreds it, and the trail says that the tag's hold covers the data$"
)]
async fn then_by_the_tag(w: &mut KisekiWorld, name: String) {
    let id = tenant_id(&name).to_string();
    let done = as_tenant(w, &name, &["shred", &id, "--yes"]);
    done.expect("the tag makes a hold");
    assert!(shredded(w, &name).await, "the keys are still delivered");
    let what =
        "applied, under the hold that a HIPAA tag makes: the data stays, and is unreadable: \
                crypto-shred by the tenant";
    in_the_trail(w, &id, what).await;
}

/// Within 10 s the trail of `tenant` has a record that ends with `what`.
async fn in_the_trail(w: &KisekiWorld, tenant: &str, what: &str) {
    let g = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let trail = tenant_audit_events_on_node(g.node(1), tenant).await;
        let mut said = trail.iter().filter_map(|e| e["description"].as_str());
        if said.any(|text| text.ends_with(what)) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "ADR-010: {what:?} is not in the trail: {trail:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
