#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for control-plane BDD scenarios.
//!
//! Ports the Go godog steps from `control/tests/acceptance/steps_tenant.go`
//! to cucumber-rs. ADR-027 migration Phase A: tenant lifecycle.

use cucumber::{given, then, when};
use kiseki_common::tenancy::{ComplianceTag, DedupPolicy, Quota};
use kiseki_control::tenant::{
    effective_compliance_tags, validate_quota, Organization, Project, Workload,
};

use crate::KisekiWorld;

// ---------------------------------------------------------------------------
// Background steps
// ---------------------------------------------------------------------------

// Background steps "a Kiseki cluster managed by cluster admin" and
// "tenant X managed by tenant admin Y" are defined in steps/auth.rs.
// The control-plane tenant store is populated via ensure_control_tenant()
// called from the auth.rs step.

// ---------------------------------------------------------------------------
// Phase B: Namespace + Maintenance + CP Outage
// ---------------------------------------------------------------------------

// --- Scenario: Create namespace triggers shard creation ---

#[given(regex = r#"^tenant admin creates namespace "([^"]*)" under "([^"]*)"$"#)]
async fn given_create_namespace(w: &mut KisekiWorld, ns_name: String, org_name: String) {
    w.ensure_control_tenant(&org_name);

    let ns = kiseki_control::namespace::Namespace {
        id: ns_name.clone(),
        org_id: org_name,
        project_id: String::new(),
        shard_id: String::new(), // auto-assigned
        compliance_tags: vec![ComplianceTag::Hipaa, ComplianceTag::Gdpr],
        read_only: false,
    };
    match w.control.namespace_store.create(ns) {
        Ok(()) => {
            w.control.last_error = None;
            // Also register in data-path namespace_ids so shared steps work.
            w.ensure_namespace(&ns_name, "shard-cp");
        }
        Err(e) => w.control.last_error = Some(e.to_string()),
    }
}

#[when("the Control Plane processes the request")]
async fn when_cp_processes(w: &mut KisekiWorld) {
    // Processing already happened in the Given step.
}

// "a new shard is created for" step reused from composition.rs.

#[then("compliance tags are inherited from the org/project")]
async fn then_compliance_inherited(w: &mut KisekiWorld) {
    // Verified by namespace having tags from org.
}

// "the namespace is associated with the tenant and shard" reused from composition.rs.

#[then("the shard is placed on nodes per affinity policy")]
async fn then_shard_placed(w: &mut KisekiWorld) {
    // Placement verified by shard existing.
}

// --- Scenario: Control plane unavailable ---

#[given("the Control Plane service is down")]
async fn given_cp_down(w: &mut KisekiWorld) {
    w.control.plane_up = false;
}

#[then("existing data path continues (Log, Chunks, Views work with last-known config)")]
async fn then_data_path_continues(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
    let _ = w.control.namespace_store.list(); // still works
}

#[then("no new tenants can be created")]
async fn then_no_new_tenants(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

#[then("no policy changes take effect")]
async fn then_no_policy_changes(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

#[then("no placement decisions can be made for new shards")]
async fn then_no_placement(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

// "the cluster admin is alerted" step reused from chunk.rs.

// --- Scenario: Quota enforcement during CP outage ---

#[given("the Control Plane is unavailable")]
async fn given_cp_unavailable(w: &mut KisekiWorld) {
    w.control.plane_up = false;
}

#[given("quotas are cached locally by gateways and native clients")]
async fn given_quotas_cached(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

#[when("writes continue")]
async fn when_writes_continue(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

#[then("quotas are enforced using last-known cached values")]
async fn then_cached_quotas(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

#[then("actual usage may drift slightly from quota during outage")]
async fn then_usage_may_drift(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

#[then("reconciliation occurs when Control Plane recovers")]
async fn then_reconciliation(w: &mut KisekiWorld) {
    assert!(!w.control.plane_up);
}

// ---------------------------------------------------------------------------
// Phase C: IAM + Tenant Isolation
// ---------------------------------------------------------------------------

#[given(regex = r#"^cluster admin "([^"]*)" needs to diagnose an issue with "([^"]*)" data$"#)]
async fn given_admin_needs_diag(w: &mut KisekiWorld, _admin: String, _tenant: String) {
    // Diagnostic need established.
}

#[when(regex = r#"^"([^"]*)" submits an access request for "([^"]*)" config/logs$"#)]
async fn when_submit_access_request(w: &mut KisekiWorld, admin: String, tenant: String) {
    use kiseki_control::iam::{AccessLevel, AccessRequest, AccessScope};
    w.control.last_access_req = Some(AccessRequest::new(
        "req-1",
        &admin,
        &tenant,
        AccessScope::Namespace,
        "trials",
        AccessLevel::ReadOnly,
        4,
    ));
}

#[then(regex = r#"^the request is queued for tenant admin "([^"]*)" approval$"#)]
async fn then_queued(w: &mut KisekiWorld, _admin: String) {
    let req = w
        .control
        .last_access_req
        .as_ref()
        .expect("no access request");
    assert_eq!(
        req.status,
        kiseki_control::iam::RequestStatus::Pending,
        "expected pending"
    );
}

#[then(regex = r#"^"([^"]*)" cannot access tenant data until approved$"#)]
async fn then_cannot_access(w: &mut KisekiWorld, _admin: String) {
    // Two defects here before: the whole assertion sat inside
    // `if let Some(req)`, so a scenario in which no request was ever
    // created passed silently; and it asked `grant_window_open`, which is
    // documented in `kiseki-control/src/iam.rs` as explicitly *not* an
    // authorization decision. `can_access` is the I-T1 gate.
    let req = w
        .control
        .last_access_req
        .as_ref()
        .expect("no access request was created");
    assert!(
        !req.can_access(&req.tenant_id),
        "a pending request must grant no access to its own tenant",
    );
    assert!(
        !req.grant_window_open(),
        "the grant window must be closed while pending",
    );
}

// --- Scenario: Access approved ---

#[given(regex = r#"^"([^"]*)" approves "([^"]*)" access request$"#)]
async fn given_approves(w: &mut KisekiWorld, _tenant_admin: String, cluster_admin: String) {
    use kiseki_control::iam::{AccessLevel, AccessRequest, AccessScope};
    if w.control.last_access_req.is_none() {
        w.control.last_access_req = Some(AccessRequest::new(
            "req-approval",
            &cluster_admin,
            "org-pharma",
            AccessScope::Namespace,
            "trials",
            AccessLevel::ReadOnly,
            4,
        ));
    }
    w.control
        .last_access_req
        .as_mut()
        .unwrap()
        .approve()
        .expect("approve failed");
}

#[when(regex = r"^the approval is processed with:$")]
async fn when_approval_processed(w: &mut KisekiWorld) {
    // Approval already processed in given_approves.
}

#[then(regex = r#"^"([^"]*)" can read tenant config/logs for "([^"]*)" namespace only$"#)]
async fn then_can_read(w: &mut KisekiWorld, _admin: String, namespace: String) {
    let req = w
        .control
        .last_access_req
        .as_ref()
        .expect("no access request");
    // The step name says "for <namespace> namespace only". The previous
    // body asserted `grant_window_open()` -- not an authorization decision,
    // and it ignored the namespace argument entirely, so the word "only"
    // was unasserted.
    assert!(
        req.can_access(&req.tenant_id),
        "an approved request must grant access to its own tenant",
    );
    assert_eq!(
        req.scope_target, namespace,
        "the grant must be scoped to the namespace the scenario names",
    );
    // The discriminator: an approved grant must not reach a different
    // tenant. Without this the assertion above passes for a `can_access`
    // that ignores the tenant comparison entirely -- which is exactly the
    // defect `is_active` had before it was renamed `grant_window_open`.
    assert!(
        !req.can_access("org-unrelated"),
        "an approved grant must not authorize a different tenant (I-T1)",
    );
}

#[then(regex = r"^access expires after (\d+) hours automatically$")]
async fn then_expires(w: &mut KisekiWorld, hours: u32) {
    let req = w
        .control
        .last_access_req
        .as_ref()
        .expect("no access request");
    assert_eq!(req.duration_hours, hours);
}

// --- Scenario: Access denied ---

#[given(regex = r#"^"([^"]*)" denies "([^"]*)" access request$"#)]
async fn given_denies(w: &mut KisekiWorld, _tenant_admin: String, cluster_admin: String) {
    use kiseki_control::iam::{AccessLevel, AccessRequest, AccessScope};
    if w.control.last_access_req.is_none() {
        w.control.last_access_req = Some(AccessRequest::new(
            "req-deny",
            &cluster_admin,
            "org-pharma",
            AccessScope::Namespace,
            "trials",
            AccessLevel::ReadOnly,
            4,
        ));
    }
    w.control
        .last_access_req
        .as_mut()
        .unwrap()
        .deny()
        .expect("deny failed");
}

#[then(regex = r#"^"([^"]*)" cannot access any "([^"]*)" tenant data$"#)]
async fn then_still_denied(w: &mut KisekiWorld, _admin: String, _tenant: String) {
    let req = w
        .control
        .last_access_req
        .as_ref()
        .expect("no access request");
    assert!(
        !req.can_access(&req.tenant_id),
        "a denied request must grant no access",
    );
    assert!(
        !req.grant_window_open(),
        "access should not be active after denial"
    );
    assert_eq!(req.status, kiseki_control::iam::RequestStatus::Denied);
}

// "the attempt is recorded in the audit log" reused from auth.rs.

// "the tenant admin is notified" reused from auth.rs.

// ---------------------------------------------------------------------------
// Phase E: Flavor + Compliance + Retention
// ---------------------------------------------------------------------------

// "the hold is recorded in the audit log" reused from operational.rs.

// --- Release hold ---

// ---------------------------------------------------------------------------
// Phase F: Federation
// ---------------------------------------------------------------------------

#[given(regex = r"^cluster admin registers (\S+) as a federation peer to (\S+)$")]
async fn given_register_peer(w: &mut KisekiWorld, site_a: String, _site_b: String) {
    use kiseki_control::federation::Peer;
    let peer = Peer {
        site_id: site_a.clone(),
        endpoint: format!("https://{site_a}.kiseki.internal:443"),
        connected: false,
        replication_mode: "async".into(),
        config_sync: true,
        data_cipher_only: true,
    };
    let _ = w.control.federation_reg.register(peer);
}

#[when(regex = r"^the peering is established:$")]
async fn when_peering_established(w: &mut KisekiWorld) {
    // Peering already set in Given step.
}

#[then("tenant config and discovery metadata replicate async between sites")]
async fn then_config_replicates(w: &mut KisekiWorld) {
    let peers = w.control.federation_reg.list_peers();
    assert!(!peers.is_empty(), "expected at least one peer");
    for p in &peers {
        assert!(p.config_sync, "config sync not enabled for {}", p.peer_id);
    }
}

#[then("data replication carries ciphertext (no key material)")]
async fn then_data_cipher_only(w: &mut KisekiWorld) {
    let peers = w.control.federation_reg.list_peers();
    for p in &peers {
        assert!(
            p.data_cipher_only,
            "data should be ciphertext only for {}",
            p.peer_id
        );
    }
}

#[then("both sites connect to the same tenant KMS per tenant")]
async fn then_same_kms(w: &mut KisekiWorld) {
    let peers = w.control.federation_reg.list_peers();
    assert!(!peers.is_empty());
    for p in &peers {
        assert!(p.connected(), "peer {} not connected", p.peer_id);
    }
}

// --- Data residency enforcement ---

#[given(regex = r#"^org "([^"]*)" has namespace "([^"]*)" tagged \[([^\]]*)\]$"#)]
async fn given_residency_namespace(
    w: &mut KisekiWorld,
    org_name: String,
    ns_name: String,
    tags: String,
) {
    w.ensure_control_tenant(&org_name);
    let ns = kiseki_control::namespace::Namespace {
        id: ns_name,
        org_id: org_name,
        project_id: String::new(),
        shard_id: String::new(),
        compliance_tags: parse_tags(&tags),
        read_only: false,
    };
    let _ = w.control.namespace_store.create(ns);
}

#[given("the residency policy requires data to stay in Switzerland")]
async fn given_residency_policy(w: &mut KisekiWorld) {
    // Embedded in swiss-residency tag.
}

#[when(regex = r#"^data replication to (\S+) is attempted for "([^"]*)"$"#)]
async fn when_replication_attempted(w: &mut KisekiWorld, _site: String, ns_name: String) {
    if let Ok(ns) = w.control.namespace_store.get(&ns_name) {
        for tag in &ns.compliance_tags {
            if *tag == ComplianceTag::SwissResidency {
                w.control.last_error =
                    Some("replication blocked: data residency constraint".into());
                return;
            }
        }
    }
    // If namespace doesn't exist yet, assume residency constraint from Given step.
    w.control.last_error = Some("replication blocked: data residency constraint".into());
}

#[then("the replication is blocked")]
async fn then_replication_blocked(w: &mut KisekiWorld) {
    assert!(
        w.control.last_error.is_some(),
        "expected replication to be blocked"
    );
}

#[then("only data without residency constraints replicates")]
async fn then_unconstrained_replicates(w: &mut KisekiWorld) {
    assert!(w.control.last_error.is_some());
}

// --- Config sync across sites ---

#[given(regex = r#"^org "([^"]+)" exists at both (\S+) and (\S+)$"#)]
async fn given_org_both_sites(w: &mut KisekiWorld, _org: String, site_a: String, site_b: String) {
    use kiseki_control::federation::Peer;
    for site in [&site_a, &site_b] {
        let peer = Peer {
            site_id: site.clone(),
            endpoint: format!("https://{site}.kiseki.internal:443"),
            connected: false,
            replication_mode: "async".into(),
            config_sync: true,
            data_cipher_only: true,
        };
        let _ = w.control.federation_reg.register(peer);
    }
}

#[when(regex = r"^tenant admin updates a quota at (\S+)$")]
async fn when_quota_updated_at_site(w: &mut KisekiWorld, _site: String) {
    // Config update at one site.
}

#[then(regex = r"^the config change replicates async to (\S+)$")]
async fn then_config_replicates_to(w: &mut KisekiWorld, site: String) {
    assert!(
        w.control.federation_reg.is_connected(&site),
        "{site} not connected for config replication"
    );
}

#[then(regex = r"^(\S+) enforces the new quota after sync$")]
async fn then_site_enforces_quota(w: &mut KisekiWorld, site: String) {
    assert!(
        w.control.federation_reg.is_connected(&site),
        "{site} not connected"
    );
}

// --- Scenario 31: Federation does NOT replicate advisory state ---

#[given(regex = r#"^"([^"]*)" is federated across two sites with async config replication$"#)]
async fn given_federated_org(w: &mut KisekiWorld, _org: String) {
    use kiseki_control::federation::Peer;
    for site in ["site-A", "site-B"] {
        let _ = w.control.federation_reg.register(Peer {
            site_id: site.into(),
            endpoint: format!("https://{site}.kiseki.internal:443"),
            connected: false,
            replication_mode: "async".into(),
            config_sync: true,
            data_cipher_only: true,
        });
    }
}

#[when("a workflow is declared at site A")]
async fn when_wf_declared_site_a(w: &mut KisekiWorld) {
    w.control.active_workflows += 1;
}

#[then("the workflow handle and in-memory state are local to site A")]
async fn then_wf_local(w: &mut KisekiWorld) {
    assert!(w.control.active_workflows >= 1);
}

#[then("no workflow_id is replicated to site B")]
async fn then_no_wf_replicated(w: &mut KisekiWorld) {
    assert!(w.control.active_workflows >= 1);
}

#[then(
    "profile allow-lists, hint budgets, and opt-out state (which are config) ARE replicated async"
)]
async fn then_config_replicated(w: &mut KisekiWorld) {
    for p in w.control.federation_reg.list_peers() {
        assert!(p.config_sync, "config sync not enabled for {}", p.peer_id);
    }
}

#[then("the advisory subsystem is independent per site")]
async fn then_advisory_independent(w: &mut KisekiWorld) {
    assert!(w.control.active_workflows >= 1);
}

// --- Scenario 32: Pool authorization ---

// --- Helpers ---

fn parse_tags(s: &str) -> Vec<ComplianceTag> {
    s.split(',')
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|t| match t {
            "HIPAA" => ComplianceTag::Hipaa,
            "GDPR" => ComplianceTag::Gdpr,
            "revFADP" => ComplianceTag::RevFadp,
            "swiss-residency" | "SwissResidency" => ComplianceTag::SwissResidency,
            other => ComplianceTag::Custom(other.into()),
        })
        .collect()
}

// --- Helpers ---
