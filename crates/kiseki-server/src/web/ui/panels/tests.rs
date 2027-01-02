use kiseki_common::ids::{NamespaceId, NodeId, OrgId};
use kiseki_composition::namespace::ComplianceTag;
use kiseki_control::organizations::OrganizationName;

use super::super::tests::{answer, open, ui, BAD};
use super::super::{without_tls, Ui, PANELS};
use super::*;
use crate::cluster_control::{ControlCommand, NamespaceFidelity};
use crate::web::events::Category;

async fn panel(ui: &Ui, id: &str) -> String {
    let path = format!("/ui/panel/{id}");
    let (head, said) = answer(without_tls(ui.clone(), open()), &path).await;
    assert!(head.status().is_success(), "{id}: {said}");
    said
}

fn is_text(said: &str) {
    assert!(said.contains("&lt;script&gt;alert(1)"), "{said}");
    assert!(
        !said.contains("<script") && !said.contains("<img"),
        "{said}"
    );
}

#[test]
fn a_time_is_what_the_calendar_says() {
    for (ms, said) in [
        (0, "1970-01-01 00:00:00 UTC"),
        (951_782_400_000, "2000-02-29 00:00:00 UTC"),
        (951_868_800_000, "2000-03-01 00:00:00 UTC"),
        (1_798_479_620_007, "2026-12-28 17:40:20 UTC"),
        (4_107_542_400_000, "2100-03-01 00:00:00 UTC"),
    ] {
        assert_eq!(when(ms), said);
    }
    assert_eq!(bytes(1023), "1023 B");
    assert_eq!(bytes(1 << 40), "1.0 TiB");
    assert_eq!(bytes(3 << 19), "1.5 MiB");
    assert_eq!(many(999_999), "999999");
    assert_eq!(many(1_851_431_760), "1.8 billion");
    assert_eq!(many(u64::MAX), "18446744.0 trillion");
}

fn node(says: Says, metrics: &str) -> NodeSnapshot {
    NodeSnapshot {
        node_id: "host-2:9090".into(),
        address: "host-2:9090".into(),
        healthy: says == Says::Well,
        says,
        figures: Some(metrics.to_owned().into()),
        fetched_at: std::time::Instant::now(),
    }
}

fn alerts(node: &NodeSnapshot) -> String {
    list(alerts_of(node)).into_string()
}

#[test]
fn what_needs_somebody_is_said_and_nothing_else() {
    assert_eq!(alerts(&node(Says::Well, "")), "<ul></ul>");
    assert!(alerts(&node(Says::Nothing, "")).contains("does not answer"));
    let none = alerts(&node(Says::NoMasterKey, ""));
    assert!(none.contains("no system master key"), "{none}");

    let room = |used| {
        let of = |kind, n| format!("kiseki_node_metadata_capacity_bytes{{kind=\"{kind}\"}} {n}\n");
        let limits = of("total", 100) + &of("soft_limit", 50) + &of("hard_limit", 75);
        alerts(&node(Says::Well, &(limits + &of("used", used))))
    };
    assert_eq!(room(49), "<ul></ul>");
    assert!(room(50).contains("over the soft limit"));
    assert!(room(75).contains("over the hard limit"));

    let sign = |on| format!("kiseki_memory_exposed{{sign=\"debugger\"}} {on}\n");
    assert_eq!(alerts(&node(Says::Well, &sign(0))), "<ul></ul>");
    let open = alerts(&node(Says::Well, &sign(1)));
    assert!(open.contains("get at the keys in it (debugger)"), "{open}");

    let mut full = node(Says::Well, "");
    let of = &mut full.figures.as_mut().unwrap().summary;
    of.storage_total_bytes = 100;
    of.storage_used_bytes = 84;
    assert_eq!(alerts(&full), "<ul></ul>");
    let of = &mut full.figures.as_mut().unwrap().summary;
    of.storage_used_bytes = 85;
    of.shared_disk = vec!["the log".into()];
    let both = alerts(&full);
    assert!(both.contains("85 % full"), "{both}");
    assert!(both.contains("disk of the system: the log"), "{both}");
}

/// What is not known is not 0, and not nothing to look at.
#[test]
fn a_node_that_gives_no_figures_is_looked_at() {
    for says in [Says::Well, Says::NoMasterKey] {
        let mut mute = node(says, "");
        mute.figures = None;
        let said = alerts(&mute);
        assert!(said.contains("does not say how it is"), "{said}");
        let shown = health_of_nodes("", std::slice::from_ref(&mute)).into_string();
        assert_eq!(shown.matches("<td>-</td>").count(), 5, "{shown}");
        assert_eq!(cluster_max_files(&[mute]), None);
    }
}

/// What is from a while ago says so, and what is of now does not.
#[test]
fn what_another_node_said_has_its_age() {
    let shown = |ago: u64| {
        let mut other = node(Says::Well, "");
        other.fetched_at -= std::time::Duration::from_secs(ago);
        health_of_nodes("", &[other]).into_string()
    };
    assert!(shown(12).contains("12 s ago"), "{}", shown(12));
    assert!(!shown(0).contains("ago"), "{}", shown(0));
}

/// The sign of being well is for a node that has said that it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_not_well_because_nobody_drains_it() {
    let ui = ui(false).await;
    for (id, says) in [(2, Says::Well), (3, Says::Nothing), (4, Says::NoMasterKey)] {
        let mut other = node(says, "");
        other.address = format!("host-{id}:9090");
        let all = ui.node.aggregator.snapshots();
        all.write().await.insert(other.address.clone(), other);
    }
    let shown = panel(&ui, "nodes").await;
    let row = |id: u64| {
        let from = shown.find(&format!(">Node {id}<")).expect("a row");
        shown[from..].split("</tr>").next().unwrap()
    };
    assert!(row(2).contains("class=\"well\""), "{}", row(2));
    for (id, why) in [
        // This one: nobody has given it a key in this test.
        (1, "no master key"),
        (3, "does not answer"),
        (4, "no master key"),
        (5, "not been asked yet"),
    ] {
        let row = row(id);
        assert!(
            row.contains(why) && !row.contains("class=\"well\""),
            "{row}"
        );
    }
}

/// A shard that is being retired is not in maintenance either, and takes no writes.
#[test]
fn a_shard_is_not_said_to_take_writes() {
    let shown = |leader: &str, maintenance| {
        let shard = pb::AdminShardInfo {
            leader_node: leader.into(),
            maintenance,
            ..Default::default()
        };
        let all = table_of_shards(&[shard]).into_string();
        assert!(!all.contains("takes writes"), "{all}");
        let last = all.rfind("<td>").expect("a row");
        all[last..].to_owned()
    };
    assert!(shown("node-1", false).contains(">no<"));
    assert!(shown("node-1", true).contains("in maintenance"));
    assert!(shown("", false).contains("not known"));
    assert!(shown("", true).contains("in maintenance"));
}

/// What a node said before it fell silent is not shown as if it held now.
#[test]
fn a_node_that_is_silent_has_no_numbers() {
    let mut silent = node(
        Says::Nothing,
        "kiseki_memory_exposed{sign=\"debugger\"} 1\n",
    );
    let of = &mut silent.figures.as_mut().unwrap().summary;
    of.gateway_requests = 4711;
    let shown = health_of_nodes("host-1:9090", std::slice::from_ref(&silent)).into_string();
    assert!(
        shown.contains("no answer") && !shown.contains("4711"),
        "{shown}"
    );
    assert!(!alerts(&silent).contains("debugger"));
}

/// Every node has every shard, so what one more node could hold does not count.
#[test]
fn the_node_with_the_least_room_says_how_many_files_fit() {
    let of = |says, soft: u64| {
        let soft = format!("kiseki_node_metadata_capacity_bytes{{kind=\"soft_limit\"}} {soft}\n");
        node(says, &soft)
    };
    let one = crate::system_disk::PER_FILE_METADATA_FOOTPRINT_BYTES;
    let all = [
        of(Says::Well, 30 * one),
        of(Says::Well, 20 * one),
        of(Says::Nothing, 10 * one),
        node(Says::Well, ""),
    ];
    assert_eq!(cluster_max_files(&all), Some(20));
    assert_eq!(cluster_max_files(&all[2..]), None);

    let used = |used: u64| {
        let of = |kind, n| format!("kiseki_node_metadata_capacity_bytes{{kind=\"{kind}\"}} {n}\n");
        [node(
            Says::Well,
            &(of("soft_limit", 20 * one) + &of("used", used * one)),
        )]
    };
    let said = how_many_files_fit(&used(19)).unwrap();
    assert!(said.contains("about 20 files"), "{said}");
    assert_eq!(how_many_files_fit(&used(20)), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn health_says_what_is_in_maintenance_and_what_has_happened() {
    let ui = ui(false).await;
    let before = panel(&ui, "health").await;
    assert!(before.contains("has no system master key"), "{before}");
    assert!(before.contains("0 of 5 nodes are well"), "{before}");
    assert!(before.contains("host-5:9090 has not been asked yet"));
    assert!(!before.contains("maintenance"), "{before}");
    let store = ui.node.cluster_control_store.as_ref().unwrap();
    let on = ControlCommand::SetMaintenance {
        shard_id: None,
        on: true,
    };
    store.submit(on).await.unwrap();
    {
        let mut seen = ui.node.diagnostics.write().await;
        seen.events.warn(Category::Node, BAD, "first");
        seen.events.error(Category::Node, "host-2", BAD);
    }
    let after = panel(&ui, "health").await;
    assert!(
        after.contains("The whole cluster is in maintenance"),
        "{after}"
    );
    is_text(&after);
    let (second, first) = (after.find("host-2"), after.find("first"));
    assert!(second < first, "the newest is not on top: {after}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_is_shown_with_what_it_waits_for() {
    let ui = ui(false).await;
    let none = panel(&ui, "nodes").await;
    assert!(!none.contains("drains"), "{none}");
    let store = ui.node.cluster_control_store.as_ref().unwrap();
    let drain = |node| ControlCommand::SetNodeDraining {
        node_id: NodeId(node),
        draining: true,
    };
    store.submit(drain(5)).await.unwrap();
    let one = panel(&ui, "nodes").await;
    assert!(
        one.contains("drains") && one.contains("move to the other"),
        "{one}"
    );
    assert!(one.contains("kiseki-admin drain cancel 5<"), "{one}");
    assert!(!one.contains("cannot go on"), "{one}");
    assert!(one.contains("href=\"http://host-5:9443/ui\""), "{one}");
    for node in [3, 4] {
        store.submit(drain(node)).await.unwrap();
    }
    let three = panel(&ui, "nodes").await;
    let why = "It cannot go on: 3 other nodes have to take what it has, and 2 can.";
    assert_eq!(three.matches(why).count(), 3, "{three}");
    let node_id = NodeId(5);
    store
        .submit(ControlCommand::SetNodeEvicted { node_id })
        .await
        .unwrap();
    assert!(panel(&ui, "nodes").await.contains("out for good"));
}

/// What cannot be told is said to be not known, and who can tell is linked.
#[tokio::test(flavor = "multi_thread")]
async fn what_only_the_leader_knows_is_not_made_up() {
    let ui = ui(true).await;
    let caller = super::super::listener::Caller::WithoutTls;
    let look = Look {
        ui: &ui,
        services: ui.services.get().unwrap(),
        caller: &caller,
        panel: &PANELS[0],
    };
    let why = Status::failed_precondition(NOT_LEADER);
    let said = look.not_known("The tenants", &why).await.into_string();
    assert!(said.contains("The tenants: not known."), "{said}");
    assert!(said.contains("href=\"https://host-1:9443/ui\""), "{said}");
    let why = Status::unavailable(BAD);
    let said = look.not_known("The tenants", &why).await.into_string();
    is_text(&said);
    assert!(!said.contains("href"), "{said}");
    // The handlers of this one have nothing behind them.
    for id in ["tenants", "holds", "devices"] {
        let said = panel(&ui, id).await;
        assert!(said.contains("not known"), "{id}: {said}");
    }
}

#[test]
fn devices_and_their_repairs_are_text() {
    let device = pb::DeviceInfo {
        device_id: BAD.into(),
        state: "evacuating".into(),
        path: BAD.into(),
        serial: BAD.into(),
        evacuation: Some(pb::EvacuationProgress {
            problem: BAD.into(),
            lost: 3,
            ..Default::default()
        }),
        ..Default::default()
    };
    let shown = table_of_devices(&[device]).into_string();
    is_text(&shown);
    assert!(shown.contains("3 are on no node that answers."), "{shown}");
    assert!(shown.contains("It does not go on: "), "{shown}");
    let pool = pb::PoolInfo {
        pool_name: BAD.into(),
        durability_kind: BAD.into(),
        role: BAD.into(),
        ..Default::default()
    };
    is_text(&table_of_pools(&[pool]).into_string());
    let repair = pb::RepairRecord {
        detail: BAD.into(),
        state: "failed".into(),
        started_at: "ms:951782400000".into(),
        ..Default::default()
    };
    let shown = table_of_repairs(&[repair]).into_string();
    is_text(&shown);
    assert!(
        shown.contains("2000-02-29") && shown.contains("failed"),
        "{shown}"
    );
}

#[test]
fn a_node_to_be_forced_out_is_shown_with_who_asked() {
    let asked = pb::ForcedRemovalInfo {
        number: 7,
        node_id: 3,
        reason: BAD.into(),
        proposed_by: BAD.into(),
        ..Default::default()
    };
    let shown = table_of_forced(std::slice::from_ref(&asked)).into_string();
    is_text(&shown);
    assert!(shown.contains("drain force approve 7<"), "{shown}");
    let approved = pb::ForcedRemovalInfo {
        approved_by: BAD.into(),
        ..asked
    };
    let shown = table_of_forced(&[approved]).into_string();
    is_text(&shown);
    assert!(!shown.contains("drain force approve 7"), "{shown}");
}

#[test]
fn tenants_are_shown_with_their_ceilings() {
    let id = |id: &str| Some(pb::OrgId { value: id.into() });
    let organization = pb::Organization {
        org_id: id("a"),
        name: BAD.into(),
        compliance_tags: vec![pb::ComplianceTag::Hipaa.into()],
    };
    let ceiling = |of| pb::QuotaCeiling {
        org_id: id(of),
        quota: Some(pb::Quota {
            capacity_bytes: Some(5 << 30),
            ..Default::default()
        }),
    };
    let named = vec![organization];
    let shown = table_of_tenants(named.clone(), Ok(vec![ceiling("b")])).into_string();
    is_text(&shown);
    assert!(
        shown.contains("HIPAA") && shown.contains("<td>b</td>"),
        "{shown}"
    );
    assert_eq!(shown.matches("5.0 GiB").count(), 1, "{shown}");
    assert!(shown.contains("<td>no limit"), "{shown}");
    // A ceiling that cannot be told is not one that is not there.
    let shown = table_of_tenants(named, Err(Html::text("why not"))).into_string();
    assert!(
        shown.contains("not known") && !shown.contains("<td>no limit"),
        "{shown}"
    );
    assert!(shown.contains("why not"), "{shown}");
}

/// `I-T4`: a bucket's name is its tenant's.
#[test]
fn a_hold_does_not_give_away_the_name_of_a_bucket() {
    let hold = |hold_id: &str, scope| pb::KnownRetentionHold {
        hold_id: hold_id.into(),
        scope: Some(scope),
        set_ms: 951_782_400_000,
    };
    let id = "00000000-0000-0000-0000-000000000007";
    let org = pb::OrgId { value: BAD.into() };
    let shown = table_of_holds(&[
        hold(BAD, Scope::Namespace("patients-of-dr-x".into())),
        hold("", Scope::Namespace(id.into())),
        hold("x", Scope::OrgId(org)),
    ]);
    let shown = shown.into_string();
    is_text(&shown);
    assert!(!shown.contains("patients"), "{shown}");
    assert!(shown.contains("one bucket, by its name"), "{shown}");
    assert!(shown.contains(&format!("bucket {id}")), "{shown}");
    assert!(shown.contains("made by the HIPAA tag"), "{shown}");
}

/// The system's own records, the newest first. A tenant's are not among them (`I-A3`).
#[tokio::test(flavor = "multi_thread")]
async fn the_audit_panel_has_the_last_records_of_the_system() {
    let ui = ui(false).await;
    let log = ui.node.audit.as_ref().unwrap();
    for number in 0..60 {
        for tenant in [None, Some(7)] {
            log.append(crate::web::ui::tests::event(number, tenant));
        }
    }
    let mut old = crate::web::ui::tests::event(60, None);
    let text = "ReleaseRetentionHold h on namespace patients-of-dr-x: applied";
    old.description = kiseki_audit::AuditText::of_record(text.into());
    log.append(old);
    let shown = panel(&ui, "audit").await;
    is_text(&shown);
    let number = |n: u64| shown.find(&format!("system {n}."));
    assert!(number(59).is_some() && number(59) < number(58), "{shown}");
    assert!(number(11).is_some() && number(10).is_none(), "{shown}");
    assert!(!shown.contains("patients"), "{shown}");
    assert!(!shown.contains("tenant 59."), "{shown}");
}

/// Records from before the name was left out of them.
#[test]
fn an_old_record_does_not_give_away_the_name_of_a_bucket() {
    let id = "00000000-0000-0000-0000-000000000007";
    for (said, shown) in [
        (
            "SetRetentionHold h on namespace patients (ttl 5s, reason \"r\"): applied".to_owned(),
            "SetRetentionHold h on a bucket, by its name (ttl 5s, reason \"r\"): applied"
                .to_owned(),
        ),
        (
            "ReleaseRetentionHold h on namespace patients: applied".to_owned(),
            "ReleaseRetentionHold h on a bucket, by its name: applied".to_owned(),
        ),
        (
            "SetRetentionHold h on namespace patients".to_owned(),
            "SetRetentionHold h on a bucket, by its name".to_owned(),
        ),
        (
            format!("SetRetentionHold h on namespace {id} (ttl 5s, reason \"r\"): applied"),
            format!("SetRetentionHold h on namespace {id} (ttl 5s, reason \"r\"): applied"),
        ),
        (
            format!("SetNamespaceRights on namespace {id}: applied"),
            format!("SetNamespaceRights on namespace {id}: applied"),
        ),
        (
            "Something else: on.".to_owned(),
            "Something else: on.".to_owned(),
        ),
    ] {
        assert_eq!(without_a_bucket(&said), shown);
    }
}

#[test]
fn a_retirement_is_shown_with_what_is_left() {
    assert!(retirement(&serde_json::Value::Null)
        .into_string()
        .contains("None."));
    let mut said = serde_json::json!({
        "id": "7", "up_to": 3, "by": BAD, "reason": BAD, "asked_at_ms": 951_782_400_000_u64,
        "through": false, "waits_for_words_only": false, "heard_at_ms": 951_868_800_000_u64,
        "nodes": [{"node_id": 2, "state": "has some", "chunk_parts": 41, "logs": 0,
                   "not_all_known": true}],
    });
    let shown = retirement(&said).into_string();
    is_text(&shown);
    assert!(
        shown.contains("41 parts of chunks") && shown.contains("epoch 3"),
        "{shown}"
    );
    assert!(
        shown.contains("keyservers said at 2000-03-01 00:00:00 UTC"),
        "{shown}"
    );
    assert!(shown.contains("not all of it is known"), "{shown}");
    assert!(
        !shown.contains("0 logs") && !shown.contains("keys destroy"),
        "{shown}"
    );
    said["through"] = true.into();
    said["nodes"][0]["not_all_known"] = false.into();
    let shown = retirement(&said).into_string();
    assert!(!shown.contains("not all of it"), "{shown}");
    assert!(shown.contains("keys destroy --retirement 7 "), "{shown}");
}

/// Each command is from the list that `kiseki-admin` tests.
#[test]
fn the_page_shows_no_other_commands() {
    for source in [
        include_str!("../panels.rs"),
        include_str!("../mod.rs"),
        include_str!("../../../static/ui.js"),
    ] {
        let code = source.lines().filter(|line| !line.trim().starts_with("//"));
        for line in code {
            assert!(!line.contains("kiseki-admin "), "{line}");
        }
    }
    assert_eq!(commands::ALL.len(), 26);
}

/// Somebody has taken it out, so it needs nobody. Any other that is silent does.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_out_and_silent_is_no_trouble() {
    let ui = ui(false).await;
    for id in [4, 5] {
        let mut silent = node(Says::Nothing, "");
        silent.address = format!("host-{id}:9090");
        let all = ui.node.aggregator.snapshots();
        all.write().await.insert(silent.address.clone(), silent);
    }
    let before = panel(&ui, "health").await;
    assert!(before.contains("host-5:9090 does not answer"), "{before}");
    let store = ui.node.cluster_control_store.as_ref().unwrap();
    let node_id = NodeId(5);
    let draining = true;
    let drain = ControlCommand::SetNodeDraining { node_id, draining };
    store.submit(drain).await.unwrap();
    let evict = ControlCommand::SetNodeEvicted { node_id };
    store.submit(evict).await.unwrap();
    let after = panel(&ui, "health").await;
    assert!(!after.contains("host-5"), "{after}");
    assert!(after.contains("host-4:9090 does not answer"), "{after}");
    assert!(after.contains("of 4 nodes are well"), "{after}");
}

/// `I-T4`: of a tenant there is what the cluster's admins call it and its tags, and nothing that
/// it made itself.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_tenant_made_is_not_on_the_page() {
    let ui = ui(false).await;
    let tenant_id = OrgId(uuid::Uuid::from_u128(7));
    let store = ui.node.cluster_control_store.as_ref().unwrap();
    let organization = ControlCommand::CreateOrganization {
        tenant_id,
        name: OrganizationName::new(BAD.into()),
        tags: vec![ComplianceTag::Hipaa],
    };
    store.submit(organization).await.unwrap();
    let namespace = ControlCommand::CreateNamespace {
        namespace_id: "secret-7".into(),
        tenant_id,
        shards: Vec::new(),
        fidelity: NamespaceFidelity::default(),
    };
    store.state().apply_for_tests(&namespace).await;
    let tenants = panel(&ui, "tenants").await;
    is_text(&tenants);
    assert!(tenants.contains(&tenant_id.0.to_string()), "{tenants}");
    assert!(tenants.contains("HIPAA"), "{tenants}");
    let id = NamespaceId::named("secret-7").0.to_string();
    for one in PANELS {
        let shown = panel(&ui, one.id).await;
        let told = shown.contains("secret-7") || shown.contains(&id);
        assert!(!told, "{}: {shown}", one.id);
    }
}

#[test]
fn what_was_removed_is_said_only_if_something_was() {
    assert_eq!(removed_before(0), Html::default());
    let said = removed_before(86_400_000).into_string();
    assert!(said.contains("before 1970-01-02 00:00:00 UTC may have been removed"));
}
