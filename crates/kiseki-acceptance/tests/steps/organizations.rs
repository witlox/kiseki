//! ADR-025, I-K9, I-T4, I-A7: organizations, and what a cluster admin sees of a tenant, with
//! `kiseki-admin` and real servers.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use serde_json::{json, Value};

use super::cluster_harness::acquire_cluster_1_mtls;
use super::mtls_certs::TenantClientCert;
use super::multi_node::{cluster, cluster_mut};
use super::multi_node_admin::{admin_get, tenant_audit_events_on_node};
use super::native_gateway::tenant_https;
use super::s3_keys::{admin, admin_with, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const NODES: [u64; 3] = [1, 2, 3];
/// Who asks for access in these scenarios.
const ASKS: &str = "ops-read";
const NO_APPROVAL: &str = "access request";

/// What a scenario has made.
#[derive(Clone, Debug, Default)]
pub struct Made {
    /// Like no other text in the cluster.
    name: String,
    /// The id that the tool printed.
    tenant: String,
    /// What two admins were told who asked at the same moment.
    told: Vec<Result<Value, String>>,
    tenants: Vec<Tenant>,
}

/// A tenant with one bucket and one object in it.
#[derive(Clone, Debug)]
struct Tenant {
    id: String,
    bucket: String,
    object: String,
}

impl Tenant {
    fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            bucket: format!("owned-{}", uuid::Uuid::new_v4().simple()),
            object: String::new(),
        }
    }

    fn namespace(&self) -> String {
        NamespaceId::named(&self.bucket).0.to_string()
    }
}

fn cluster_admin(w: &KisekiWorld, name: &str) -> TenantClientCert {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    certs.mint_admin_cert(name)
}

fn own_admin(w: &KisekiWorld, tenant: &str) -> TenantClientCert {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    certs.mint_tenant_admin_cert(tenant)
}

/// The tool, told of this one node.
fn at(w: &KisekiWorld, node: u64, who: &TenantClientCert, args: &[&str]) -> Result<Value, String> {
    let address = format!("localhost:{}", cluster(w).node(node).ports.grpc_data);
    admin_with(w, who, 0, &[args, &["--control", &address]].concat())
}

fn text(of: &Value, field: &str) -> String {
    of[field].as_str().expect(field).to_owned()
}

/// Store an object, as the tenant's own client. Its composition's id.
async fn store(w: &KisekiWorld, node: u64, of: &Tenant) -> String {
    let client = tenant_https(cluster(w), OrgId(of.id.parse().unwrap())).expect("a client");
    let port = cluster(w).node(node).ports.s3_http;
    let url = format!("https://localhost:{port}/{}/what-it-keeps", of.bucket);
    let deadline = Instant::now() + PATIENCE;
    loop {
        let put = client.put(&url).body("what the tenant keeps").send().await;
        let put = put.expect("an answer");
        let status = put.status().as_u16();
        if status == 200 {
            let id = put.headers()["etag"].to_str().unwrap();
            return id.trim_matches('"').to_owned();
        }
        // The node may not have the bucket or its rights yet.
        let again = matches!(status, 403 | 404 | 503) && Instant::now() < deadline;
        assert!(again, "PUT {url}: {status}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Its admin makes a bucket, lets the tenant's clients in, and one stores an object.
async fn bucket(w: &KisekiWorld, of: &mut Tenant) {
    let ops = cluster_admin(w, "ops-tenants");
    let bounds = ["shards", "bounds", &of.id, "min=1", "max=1"];
    admin_with(w, &ops, 0, &bounds).expect("shards bounds");
    let make = ["bucket", "make", &of.bucket, "shards=1"];
    admin(w, &of.id, 0, &make).expect("bucket make");
    let open = rights_file(&format!("{OPEN}\n"));
    let path = open.path().to_str().expect("a path");
    let set = ["rights", "set", &of.bucket, path];
    admin(w, &of.id, 0, &set).expect("rights set");
    of.object = store(w, 1, of).await;
}

/// Each node's own copy, if it can tell, has the organization with what it was given.
fn listed_by_each(w: &KisekiWorld, want: &Value) {
    let ops = cluster_admin(w, "ops-tenants");
    for node in NODES {
        let all = at(w, node, &ops, &["tenant", "list"]).expect("tenant list");
        let all = all["organizations"].as_array().expect("a list").clone();
        let named: Vec<_> = all.iter().filter(|o| o["name"] == want["name"]).collect();
        assert_eq!(named, [want], "node-{node}");
    }
}

#[when("a cluster admin makes an organization with the HIPAA tag with kiseki-admin")]
async fn when_made(w: &mut KisekiWorld) {
    let name = format!("marker-{}", uuid::Uuid::new_v4().simple());
    let ops = cluster_admin(w, "ops-tenants");
    let create = ["tenant", "create-org", &name, "--tag", "hipaa"];
    let made = admin_with(w, &ops, 0, &create).expect("tenant create-org");
    w.organizations = Made {
        tenant: text(&made, "tenant_id"),
        name,
        ..Made::default()
    };
}

/// I-K9 after the restart as before it: what a node shows is also what it goes by.
#[then(
    "every node asked alone lists it with its name and its tag, and compression stays off for it"
)]
async fn then_listed(w: &mut KisekiWorld) {
    let Made { name, tenant, .. } = w.organizations.clone();
    let want = json!({ "tenant_id": tenant, "name": name, "compliance_tags": ["hipaa"] });
    listed_by_each(w, &want);
    let own = own_admin(w, &tenant);
    for node in NODES {
        let seen = at(w, node, &own, &["tenant", "describe"]).expect("tenant describe");
        assert_eq!(seen, want, "node-{node}");
    }
    let refused = admin(w, &tenant, 0, &["compression", "on"]).expect_err("turned on");
    assert!(refused.contains("HIPAA applies to the tenant"), "{refused}");
}

#[when("all three nodes are stopped and started again")]
async fn when_restarted(w: &mut KisekiWorld) {
    cluster_mut(w).restart_all().await.expect("started");
}

#[then("no audit record of any node has its name")]
async fn then_no_name(w: &mut KisekiWorld) {
    let Made { name, tenant, .. } = w.organizations.clone();
    for node in cluster(w).nodes() {
        let deadline = Instant::now() + PATIENCE;
        let its_own = loop {
            let events = tenant_audit_events_on_node(node, &tenant).await;
            let all = Value::from(events).to_string();
            if all.contains("CreateOrganization") {
                break all;
            }
            assert!(Instant::now() < deadline, "node-{}: {all}", node.node_id);
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let of_the_cluster = "admin/audit/query?local_only=true&limit=1000";
        let (status, of_the_cluster) = admin_get(node, of_the_cluster).await;
        assert_eq!(status, 200, "{of_the_cluster}");
        for all in [its_own, of_the_cluster.to_string()] {
            assert!(!all.contains(&name), "node-{}: {all}", node.node_id);
        }
    }
}

#[when("two cluster admins make an organization of the same name at the same moment")]
async fn when_both(w: &mut KisekiWorld) {
    let name = format!("twice-{}", uuid::Uuid::new_v4().simple());
    let create = ["tenant", "create-org", &name];
    let world = &*w;
    let told = std::thread::scope(|threads| {
        let asked = ["ops-one", "ops-two"].map(|who| {
            threads.spawn(move || admin_with(world, &cluster_admin(world, who), 0, &create))
        });
        asked.map(|asks| asks.join().expect("an answer"))
    });
    w.organizations = Made {
        name,
        told: told.to_vec(),
        ..Made::default()
    };
}

#[then("one of them gets a tenant's id, and the other is told that the name is taken")]
async fn then_one(w: &mut KisekiWorld) {
    let told = w.organizations.told.clone();
    let made: Vec<_> = told.iter().filter_map(|told| told.as_ref().ok()).collect();
    assert_eq!(made.len(), 1, "{told:?}");
    w.organizations.tenant = text(made[0], "tenant_id");
    let refused = told.iter().find_map(|told| told.as_ref().err()).unwrap();
    assert!(refused.contains("has this name"), "{refused}");
    assert!(!refused.contains(&w.organizations.name), "{refused}");
}

#[then("every node asked alone lists that name once, and nobody gets it later")]
async fn then_once(w: &mut KisekiWorld) {
    let Made { name, tenant, .. } = w.organizations.clone();
    let want = json!({ "tenant_id": tenant, "name": name, "compliance_tags": [] });
    listed_by_each(w, &want);
    let ops = cluster_admin(w, "ops-two");
    let again = admin_with(w, &ops, 1, &["tenant", "create-org", &name]);
    let refused = again.expect_err("made twice");
    assert!(refused.contains("has this name"), "{refused}");
}

#[when("a tenant that nobody created gets a ceiling, makes a bucket, sets its rights and its quota, and stores an object")]
async fn when_without_a_record(w: &mut KisekiWorld) {
    let mut of = Tenant::new();
    let ops = cluster_admin(w, "ops-tenants");
    let ceiling = ["quota", "set", "tenant", &of.id, "capacity=2GiB"];
    admin_with(w, &ops, 0, &ceiling).expect("a ceiling");
    bucket(w, &mut of).await;
    admin(w, &of.id, 0, &["quota", "set", "capacity=1GiB"]).expect("quota set");
    w.organizations = Made {
        tenants: vec![of],
        ..Made::default()
    };
}

#[then("every node stores another one, and kiseki-admin says that the tenant has no record and needs none")]
async fn then_works(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    for node in NODES {
        store(w, node, &of).await;
    }
    let ops = cluster_admin(w, "ops-tenants");
    for (who, words) in [
        (own_admin(w, &of.id), &["tenant", "describe"][..]),
        (ops, &["tenant", "describe", &of.id]),
    ] {
        let none = admin_with(w, &who, 0, words).expect_err("no record");
        assert!(none.contains("needs none"), "{none}");
    }
    let own = admin(w, &of.id, 0, &["tenant", "namespaces"]).expect("its own");
    let own = own["namespaces"].as_array().expect("a list");
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(text(&own[0], "name"), of.bucket);
    assert_eq!(text(&own[0], "namespace_id"), of.namespace());
}

#[given("a storage node alone, with certificates")]
async fn given_one(w: &mut KisekiWorld) {
    let one = acquire_cluster_1_mtls().await.expect("one node with TLS");
    w.cluster.cluster_guard = Some(one.lock_owned().await);
}

#[then("it makes and lists no organization, and says that it keeps none")]
async fn then_keeps_none(w: &mut KisekiWorld) {
    let ops = cluster_admin(w, "ops-tenants");
    for words in [&["tenant", "create-org", "alone"][..], &["tenant", "list"]] {
        let refused = at(w, 1, &ops, words).expect_err("without a control plane");
        assert!(refused.contains("keeps no organizations"), "{refused}");
    }
}

/// Which tenant it is its certificate says.
#[then("a tenant stores an object there all the same")]
async fn then_stored(w: &mut KisekiWorld) {
    let of = Tenant::new();
    let client = tenant_https(cluster(w), OrgId(of.id.parse().unwrap())).expect("a client");
    let port = cluster(w).node(1).ports.s3_http;
    let url = format!("https://localhost:{port}/{}", of.bucket);
    let made = client.put(&url).send().await.expect("an answer").status();
    assert_eq!(made.as_u16(), 200, "PUT {url}");
    store(w, 1, &of).await;
}

#[given("two tenants with a bucket and an object each")]
async fn given_two(w: &mut KisekiWorld) {
    let mut tenants = vec![Tenant::new(), Tenant::new()];
    for of in &mut tenants {
        bucket(w, of).await;
    }
    w.organizations = Made {
        tenants,
        ..Made::default()
    };
}

/// The ids kept: the first tenant's granted and denied requests, then the second tenant's
/// granted one.
#[when("a cluster admin asks on node-1 for access to both, and on node-2 the first tenant grants one request and denies another and the second tenant grants its own")]
async fn when_asked_on_one_and_answered_on_two(w: &mut KisekiWorld) {
    let tenants = w.organizations.tenants.clone();
    let asks = cluster_admin(w, ASKS);
    let mut ids = Vec::new();
    for (of, answer) in [(0, "approve"), (0, "deny"), (1, "approve")] {
        let of = &tenants[of].id;
        let asked = at(w, 1, &asks, &["access", "request", of, "--hours", "1"]);
        let id = text(&asked.expect("access request"), "request_id");
        // Until somebody has answered, it is worth nothing.
        let early = ["tenant", "namespaces", of, "--access-request", &id];
        let refused = at(w, 3, &asks, &early).expect_err("unanswered");
        assert!(refused.contains(NO_APPROVAL), "{refused}");
        let own = own_admin(w, of);
        at(w, 2, &own, &["access", answer, &id]).expect(answer);
        ids.push(id);
    }
    w.cluster.access_request_ids = ids;
}

fn under(w: &KisekiWorld, who: &str, of: &Tenant, id: &str) -> Result<Value, String> {
    let words = ["tenant", "namespaces", &of.id, "--access-request", id];
    at(w, 3, &cluster_admin(w, who), &words)
}

/// A node has all that was there when it was asked, so no step here waits for it.
#[then(
    "node-3 lists the first tenant's namespace, and only that, under the first tenant's approval"
)]
async fn then_node_3_lists(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let granted = w.cluster.access_request_ids[0].clone();
    let seen = under(w, ASKS, &of, &granted).expect("under the approval");
    let rows = seen["namespaces"].as_array().expect("a list");
    assert_eq!(rows.len(), 1, "{seen}");
    assert_eq!(text(&rows[0], "namespace_id"), of.namespace());
    assert_eq!(rows[0]["shards"], 1, "{seen}");
    // What it is called is the tenant's.
    assert!(!seen.to_string().contains(&of.bucket), "{seen}");
}

#[then("node-3 refuses the same to another cluster admin, under the denied request and under the second tenant's approval")]
async fn then_node_3_refuses(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let ids = w.cluster.access_request_ids.clone();
    let other = w.organizations.tenants[1].clone();
    let seen = under(w, ASKS, &other, &ids[2]).expect("the second tenant's own");
    assert_eq!(
        text(&seen["namespaces"][0], "namespace_id"),
        other.namespace()
    );
    let no_such = uuid::Uuid::new_v4().to_string();
    for (who, id) in [
        ("ops-other", &ids[0]),
        (ASKS, &ids[1]),
        (ASKS, &ids[2]),
        (ASKS, &no_such),
    ] {
        let refused = under(w, who, &of, id).expect_err("refused");
        assert!(refused.contains(NO_APPROVAL), "{who} {id}: {refused}");
    }
    let words = ["tenant", "namespaces"];
    let refused = at(w, 3, &cluster_admin(w, ASKS), &words).expect_err("of no tenant");
    assert!(!refused.contains(&of.namespace()), "{refused}");
}

/// The other read of a tenant's data that an approval opens, over HTTP.
async fn read(w: &KisekiWorld, of: &Tenant, id: &str) -> (u16, Value) {
    let path = format!("admin/composition/{}?access_request={id}", of.object);
    let deadline = Instant::now() + PATIENCE;
    loop {
        let got = admin_get(cluster(w).node(3), &path).await;
        // It answers from its own copy, which may lag for a moment.
        if got.0 != 403 || Instant::now() > deadline {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[then("node-3 shows the record of the first tenant's object under that approval, and as missing under the second tenant's")]
async fn then_node_3_shows(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let ids = w.cluster.access_request_ids.clone();
    let (status, body) = read(w, &of, &ids[0]).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = read(w, &of, &ids[2]).await;
    assert_eq!(status, 404, "{body}");
    let denied = format!("admin/composition/{}?access_request={}", of.object, ids[1]);
    let (status, body) = admin_get(cluster(w).node(3), &denied).await;
    assert_eq!(status, 403, "{body}");
}

#[then("every node's audit log holds the one permitted list and the one permitted read in the first tenant's trail")]
async fn then_reads_recorded_on_every_node(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let granted = w.cluster.access_request_ids[0].clone();
    let list = format!("ListNamespaces under access request {granted}: ");
    let want = [
        format!("{list}requested"),
        format!("{list}applied"),
        format!(
            "cluster-admin read the record of object {} (access request {granted} by \
             \"CN={ASKS}\", approved by the tenant)",
            of.object
        ),
    ];
    for node in cluster(w).nodes() {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let events = tenant_audit_events_on_node(node, &of.id).await;
            let told = events.iter().filter_map(|e| e["description"].as_str());
            let is_read = |d: &&str| {
                d.starts_with("ListNamespaces") || d.starts_with("cluster-admin read the record")
            };
            let got: Vec<_> = told.filter(is_read).map(str::to_owned).collect();
            if got == want {
                break;
            }
            let late = Instant::now() > deadline;
            assert!(
                !late,
                "I-A7: node-{} holds {got:?}, not {want:?}",
                node.node_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Node 3 replays or installs the control-plane state; nothing else tells it.
#[then("after a restart node-3 still accepts the approval and refuses the denied request")]
async fn then_approval_survives_a_restart(w: &mut KisekiWorld) {
    cluster_mut(w).restart_node(3).await.expect("node-3 again");
    let of = w.organizations.tenants[0].clone();
    let ids = w.cluster.access_request_ids.clone();
    let deadline = Instant::now() + PATIENCE;
    while let Err(not_yet) = under(w, ASKS, &of, &ids[0]) {
        assert!(Instant::now() < deadline, "after a restart: {not_yet}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let refused = under(w, ASKS, &of, &ids[1]).expect_err("denied");
    assert!(refused.contains(NO_APPROVAL), "{refused}");
    let (status, body) = read(w, &of, &ids[0]).await;
    assert_eq!(status, 200, "after a restart: {body}");
}

/// The requests that `who` sees about `tenant`, at a node that did not take them.
fn requests(w: &KisekiWorld, who: &TenantClientCert, tenant: &str) -> Vec<Value> {
    let all = at(w, 3, who, &["access", "list"]).expect("access list");
    let all = all["access_requests"].as_array().expect("a list").clone();
    let about = |r: &Value| r["tenant_id"] == tenant;
    all.into_iter().filter(about).collect()
}

#[when(
    "a cluster admin asks one tenant for access to its bucket, for two hours, with kiseki-admin"
)]
async fn when_asked(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let asks = cluster_admin(w, ASKS);
    let namespace = of.namespace();
    let words = ["access", "request", &of.id, "--namespace", &namespace];
    let words = [&words[..], &["--hours", "2"]].concat();
    let id = text(
        &at(w, 1, &asks, &words).expect("access request"),
        "request_id",
    );
    let refused = under(w, ASKS, &of, &id).expect_err("unanswered");
    assert!(refused.contains(NO_APPROVAL), "{refused}");
    w.cluster.access_request_ids = vec![id];
}

#[then("that tenant's admin sees who asks for what, and no other tenant's admin does")]
async fn then_seen(w: &mut KisekiWorld) {
    let [of, other] = [0, 1].map(|n| w.organizations.tenants[n].clone());
    let id = w.cluster.access_request_ids[0].clone();
    for who in [own_admin(w, &of.id), cluster_admin(w, ASKS)] {
        let seen = requests(w, &who, &of.id);
        assert_eq!(seen.len(), 1, "{seen:?}");
        let got = |field: &str| seen[0][field].clone();
        assert_eq!(got("request_id"), id.as_str());
        assert_eq!(got("requester"), format!("CN={ASKS}"));
        assert_eq!(got("only_namespace"), of.namespace());
        assert_eq!(
            (got("access_level"), got("duration_hours")),
            ("read-only".into(), 2.into())
        );
        assert_eq!(got("state"), "waits for the tenant's admin");
    }
    for who in [own_admin(w, &other.id), cluster_admin(w, "ops-other")] {
        assert_eq!(requests(w, &who, &of.id), [] as [Value; 0]);
    }
}

#[then("neither the other tenant's admin nor the cluster admin can approve it")]
async fn then_not_theirs(w: &mut KisekiWorld) {
    let [of, other] = [0, 1].map(|n| w.organizations.tenants[n].clone());
    let id = w.cluster.access_request_ids[0].clone();
    let no_such = uuid::Uuid::new_v4().to_string();
    let foreign = own_admin(w, &other.id);
    // I-T1: to another tenant it is as if it were not there.
    let told = [&id, &no_such].map(|id| {
        let refused = at(w, 2, &foreign, &["access", "approve", id]);
        refused.expect_err("approved by another tenant")
    });
    assert_eq!(told[0], told[1]);
    let asks = cluster_admin(w, ASKS);
    let refused = at(w, 2, &asks, &["access", "approve", &id]);
    let refused = refused.expect_err("approved by who asks");
    assert!(refused.contains("tenant admin"), "{refused}");
    let seen = under(w, ASKS, &of, &id).expect_err("still unanswered");
    assert!(seen.contains(NO_APPROVAL), "{seen}");
}

#[when("that tenant's admin approves it with kiseki-admin")]
async fn when_approved(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let id = w.cluster.access_request_ids[0].clone();
    let own = own_admin(w, &of.id);
    at(w, 2, &own, &["access", "approve", &id]).expect("access approve");
}

#[then("the cluster admin sees the approval with its end, and that bucket's namespace, and another cluster admin sees neither")]
async fn then_given(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let id = w.cluster.access_request_ids[0].clone();
    let seen = requests(w, &cluster_admin(w, ASKS), &of.id);
    assert_eq!(seen[0]["state"], "approved", "{seen:?}");
    let window = seen[0]["until_ms"].as_u64().unwrap() - seen[0]["requested_ms"].as_u64().unwrap();
    let hours_2 = 2 * 3_600_000;
    assert!((hours_2..hours_2 + 600_000).contains(&window), "{seen:?}");
    let rows = under(w, ASKS, &of, &id).expect("under the approval");
    assert_eq!(rows["namespaces"][0]["namespace_id"], of.namespace());
    assert_eq!(rows["namespaces"].as_array().map(Vec::len), Some(1));
    let other = cluster_admin(w, "ops-other");
    assert_eq!(requests(w, &other, &of.id), [] as [Value; 0]);
    let refused = under(w, "ops-other", &of, &id).expect_err("another admin's");
    assert!(refused.contains(NO_APPROVAL), "{refused}");
}

/// I-C2b: a hold that somebody set can be released; one that a tag makes cannot.
#[then("retention-hold list shows a hold that the cluster admin sets on the bucket, and the one that a HIPAA tag makes")]
async fn then_holds(w: &mut KisekiWorld) {
    let of = w.organizations.tenants[0].clone();
    let ops = cluster_admin(w, "ops-tenants");
    let name = format!("held-{}", uuid::Uuid::new_v4().simple());
    let create = ["tenant", "create-org", &name, "--tag", "hipaa"];
    let tagged = admin_with(w, &ops, 0, &create).expect("tenant create-org");
    let set = ["retention-hold", "set", &name, "bucket", &of.bucket];
    let set = [&set[..], &["--reason", "litigation"]].concat();
    admin_with(w, &ops, 0, &set).expect("retention-hold set");
    let listed = || {
        let all = at(w, 3, &ops, &["retention-hold", "list"]).expect("retention-hold list");
        all["retention_holds"].as_array().expect("a list").clone()
    };
    let all = listed();
    let by_hand = all.iter().find(|h| h["hold_id"] == name.as_str());
    let by_hand = by_hand.unwrap_or_else(|| panic!("{all:?}"));
    assert_eq!(
        (&by_hand["namespace"], &by_hand["set_by"]),
        (&of.namespace().into(), &"admin".into())
    );
    assert!(by_hand["set_ms"].as_u64() > Some(0), "{by_hand}");
    let by_tag = all.iter().find(|h| h["tenant_id"] == tagged["tenant_id"]);
    assert_eq!(by_tag.expect("the tag's")["set_by"], "hipaa-tag", "{all:?}");
    let refused = admin(w, &of.id, 0, &["retention-hold", "list"]).expect_err("a tenant's admin");
    assert!(refused.contains("cluster admin"), "{refused}");
    let release = ["retention-hold", "release", &name];
    admin_with(w, &ops, 0, &release).expect("retention-hold release");
    assert!(listed().iter().all(|h| h["hold_id"] != name.as_str()));
}
