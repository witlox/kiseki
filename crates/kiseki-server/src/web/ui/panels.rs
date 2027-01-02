//! What each panel shows.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;

use kiseki_common::ids::{NodeId, SequenceNumber};
use kiseki_control::access_keys::NOT_LEADER;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::control_service_server::ControlService as _;
use kiseki_proto::v1::known_retention_hold::Scope;
use kiseki_proto::v1::storage_admin_service_server::StorageAdminService as _;
use tonic::Status;

use super::html::{Html, Stands};
use super::{commands, Look, Rpc, Shows};
use crate::cluster_control::current::CATCH_UP_WAIT;
use crate::web::admin_extra::{cluster_max_files, memory_exposed, metadata_room};
use crate::web::aggregator::{ClusterSummary, NodeSnapshot, Says};
use crate::web::events::Severity;

/// A list that is longer is cut, and says so.
const ROWS: usize = 200;
/// How many of the last events and repairs are shown.
const LAST: usize = 50;
/// From how full, in per cent, a node's data devices are worth a look.
const NEARLY_FULL: u128 = 85;

const GET_MAINTENANCE: Rpc = Rpc::Storage("GetMaintenanceMode");
const LIST_SHARDS: Rpc = Rpc::Storage("ListShards");

pub(super) async fn shown(look: &Look<'_>) -> Html {
    let now = crate::operation_records::running::now_ms();
    let node = look.ui.node.node_info.node_id;
    let read = format!("Read from node {node} at {}.", when(now));
    let inside = match look.panel.shows {
        Shows::Health => health(look).await,
        Shows::Nodes => nodes(look).await,
        Shows::Devices => devices(look).await,
        Shows::Shards => shards(look).await,
        Shows::Tenants => tenants(look).await,
        Shows::Keys => keys(look).await,
        Shows::Audit => audit(look).await,
        Shows::Holds => holds(look).await,
    };
    Html::within("p", "read", Html::text(read)).and(inside)
}

/// In UTC, from the milliseconds since 1970.
pub(super) fn when(ms: u64) -> String {
    let (days, seconds) = (ms / 86_400_000, ms / 1000 % 86_400);
    // Years begin in March, so that the leap day is a year's last. 719468 days are from there in
    // the year 0 to 1970, and 146097 in 400 years.
    let days = days + 719_468;
    let (era, of_era) = (days / 146_097, days % 146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let (month, later) = if from_march < 10 {
        (from_march + 3, 0)
    } else {
        (from_march - 9, 1)
    };
    let year = year + era * 400 + later;
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    format!("{year:04}-{month:02}-{day:02} {h:02}:{m:02}:{s:02} UTC")
}

/// As `kiseki-admin` writes sizes.
fn bytes(n: u64) -> String {
    let units = [(40, "TiB"), (30, "GiB"), (20, "MiB"), (10, "KiB")];
    match units.into_iter().find(|(shift, _)| n >> shift > 0) {
        None => format!("{n} B"),
        Some((shift, unit)) => {
            let tenths = (u128::from(n) * 10) >> shift;
            format!("{}.{} {unit}", tenths / 10, tenths % 10)
        }
    }
}

/// A number of things, in two digits: 1851431760 is 1.8 billion.
fn many(n: u64) -> String {
    let n = u128::from(n);
    let words = [
        (1_000_000_000_000, "trillion"),
        (1_000_000_000, "billion"),
        (1_000_000, "million"),
    ];
    match words.into_iter().find(|(one, _)| n >= *one) {
        None => n.to_string(),
        Some((one, word)) => {
            let tenths = n * 10 / one;
            format!("{}.{} {word}", tenths / 10, tenths % 10)
        }
    }
}

fn text(said: impl Display) -> Html {
    Html::text(said)
}

/// Nothing is a dash.
fn or_dash(said: &str) -> Html {
    text(if said.is_empty() { "-" } else { said })
}

fn list(all: impl IntoIterator<Item = Html>) -> Html {
    let items = all.into_iter().map(|one| Html::within("li", "", one));
    Html::within("ul", "", items.collect())
}

/// What it is for, and the command.
fn to_do(what: &'static str, command: &str) -> Html {
    let what = Html::text(what).and(Html::fixed(" "));
    Html::within("p", "", what.and(Html::command(command)))
}

fn cut(all: usize) -> Html {
    if all <= ROWS {
        return Html::default();
    }
    Html::sentence(format!("These are the first {ROWS} of {all}."))
}

impl Look<'_> {
    /// What stands where something cannot be told. Never an old value.
    async fn not_known(&self, what: &str, why: &Status) -> Html {
        let said = format!("{what}: not known. {}", why.message());
        let said = Html::stands(Stands::Unknown, said);
        let leader = if why.message().contains(NOT_LEADER) {
            self.leader().await
        } else {
            Html::default()
        };
        Html::within("p", "", said.and(leader))
    }

    /// A link to the node that leads the control plane.
    async fn leader(&self) -> Html {
        let Some(store) = &self.ui.node.cluster_control_store else {
            return Html::default();
        };
        let leader = store.raft().current_leader().await;
        leader.map_or_else(Html::default, |leader| {
            Html::fixed(" ").and(self.node(leader, &format!("Ask node {leader}")))
        })
    }

    /// `said`, as a link to the page of a node if its address is known.
    fn node(&self, id: u64, said: &str) -> Html {
        let peers = &self.ui.node.node_info.raft_peers;
        let host = peers.iter().find(|(peer, _)| *peer == id);
        let host = host.and_then(|(_, addr)| addr.rsplit_once(':'));
        let Some((host, _)) = host else {
            return text(said);
        };
        let scheme = if self.ui.tls { "https" } else { "http" };
        Html::link(format!("{scheme}://{host}:{}/ui", self.ui.port), said)
    }

    /// This node's copy of what the control plane has decided, once it is not behind.
    async fn control(&self) -> Result<Option<crate::cluster_control::ControlStateMachine>, Status> {
        let Some(store) = &self.ui.node.cluster_control_store else {
            return Ok(None);
        };
        let current = store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(Some(store.state()))
    }

    async fn maintenance(&self) -> Result<pb::MaintenanceMode, Status> {
        let ask = self.request(GET_MAINTENANCE, pb::GetMaintenanceModeRequest {})?;
        let got = self.services.storage.get_maintenance_mode(ask).await?;
        Ok(got.into_inner())
    }

    async fn shards(&self) -> Result<Vec<pb::AdminShardInfo>, Status> {
        let ask = self.request(LIST_SHARDS, pb::ListShardsRequest::default())?;
        Ok(self
            .services
            .storage
            .list_shards(ask)
            .await?
            .into_inner()
            .shards)
    }
}

// --- Health ---

/// What somebody has to look at, in one node.
fn alerts_of(node: &NodeSnapshot) -> Vec<Html> {
    let name = &node.address;
    let mut all = Vec::new();
    let mut add = |how, said: String| all.push(Html::stands(how, format!("{name} {said}")));
    match node.says {
        // What it said before is old.
        Says::Nothing => {
            add(Stands::Badly, "does not answer.".into());
            return all;
        }
        Says::NotAsked => {
            add(Stands::Unknown, "has not been asked yet.".into());
            return all;
        }
        Says::NoMasterKey => add(
            Stands::Badly,
            "has no system master key yet, and serves no data. Look whether the keyserver answers."
                .into(),
        ),
        Says::Well => {}
    }
    let Some(figures) = &node.figures else {
        let why =
            "does not say how it is: it gives no figures, so what else it lacks is not known.";
        add(Stands::Unknown, why.into());
        return all;
    };
    for sign in memory_exposed(&figures.metrics_text) {
        let why = "has its memory open to others, so somebody may get at the keys in it";
        add(Stands::Badly, format!("{why} ({sign})."));
    }
    let room = metadata_room(&figures.metrics_text);
    if room.hard > 0 && room.used >= room.hard {
        let why = "has no room for metadata: it is over the hard limit.";
        add(Stands::Badly, why.into());
    } else if room.soft > 0 && room.used >= room.soft {
        let why = "has little room for metadata: it is over the soft limit.";
        add(Stands::Watch, why.into());
    }
    let of = &figures.summary;
    let used = u128::from(of.storage_used_bytes) * 100;
    let used = used.checked_div(of.storage_total_bytes.into());
    if let Some(percent) = used.filter(|percent| *percent >= NEARLY_FULL) {
        add(
            Stands::Watch,
            format!("has data devices that are {percent} % full."),
        );
    }
    if !of.shared_disk.is_empty() {
        let what = of.shared_disk.join(", ");
        let why = format!("has this on the disk of the system: {what}. Give it a disk of its own.");
        add(Stands::Watch, why);
    }
    all
}

fn maintenance_alert(mode: &pb::MaintenanceMode) -> Option<Html> {
    let shards = mode.shard_ids.len();
    let said = match (mode.cluster, shards) {
        (true, _) => "The whole cluster is in maintenance and takes no writes.".to_owned(),
        (false, 0) => return None,
        (false, 1) => "1 shard is in maintenance and takes no writes.".to_owned(),
        (false, _) => format!("{shards} shards are in maintenance and take no writes."),
    };
    Some(Html::stands(Stands::Watch, said))
}

async fn health(look: &Look<'_>) -> Html {
    let state = &look.ui.node;
    state.see_this_node().await;
    let mut all = state.aggregator.all_snapshots().await;
    all.sort_by(|a, b| a.address.cmp(&b.address));
    let (maintenance, out) = tokio::join!(look.maintenance(), hosts_out_for_good(look));
    // Who has taken a node out also stops it.
    let silent = |node: &NodeSnapshot| matches!(node.says, Says::Nothing | Says::NotAsked);
    all.retain(|node| !silent(node) || !out.contains(host_of(&node.address)));

    let mut alerts: Vec<_> = all.iter().flat_map(alerts_of).collect();
    match &maintenance {
        Ok(mode) => alerts.extend(maintenance_alert(mode)),
        // A server alone has none.
        Err(_) if state.cluster_control_store.is_none() => {}
        Err(why) => alerts.push(
            look.not_known("Whether anything is in maintenance", why)
                .await,
        ),
    }
    let ClusterSummary {
        healthy_nodes: well,
        total_nodes: of,
        ..
    } = ClusterSummary::of(&all);
    let unasked = all.iter().filter(|node| node.says == Says::NotAsked);
    let how = match of - well {
        0 => Stands::Well,
        others if others == unasked.count() => Stands::Unknown,
        _ => Stands::Badly,
    };
    let count = format!("{well} of {of} nodes are well.");
    let mut page = Html::within("p", "", Html::stands(how, count));
    page.push(Html::heading("What needs somebody"));
    page.push(if alerts.is_empty() {
        Html::sentence("Nothing that this page knows of.")
    } else {
        list(alerts)
    });
    page.push(Html::heading("Nodes"));
    page.push(health_of_nodes(state.aggregator.local_addr(), &all));
    if let Some(said) = how_many_files_fit(&all) {
        page.push(Html::sentence(said));
    }
    page.push(Html::fixed(
        "<div id=\"charts\"></div><p class=\"read\">The charts (in UTC) add up what this node has seen of \
         all nodes in the last three hours.</p>",
    ));
    page.push(Html::heading("Events of the last three hours"));
    page.push(events(look).await);
    page
}

/// Nothing while a node is over its limit: then there is an alert, and no file fits, whatever
/// else is on that disk.
fn how_many_files_fit(nodes: &[NodeSnapshot]) -> Option<String> {
    let mut rooms = nodes.iter().map(|node| metadata_room(node.metrics_text()));
    if rooms.any(|room| room.soft > 0 && room.used >= room.soft) {
        return None;
    }
    let files = many(cluster_max_files(nodes)?);
    Some(format!(
        "In all, the metadata of about {files} files fits. Every node has all of it, so the one \
         with the least room decides."
    ))
}

fn host_of(address: &str) -> &str {
    address.rsplit_once(':').map_or(address, |(host, _)| host)
}

/// The hosts of the nodes that are out for good. None, if that is not known.
async fn hosts_out_for_good(look: &Look<'_>) -> BTreeSet<String> {
    let Ok(Some(state)) = look.control().await else {
        return BTreeSet::new();
    };
    let out = state.evicted_nodes().await;
    let peers = look.ui.node.node_info.raft_peers.iter();
    let peers = peers.filter(|(id, _)| out.contains(&NodeId(*id)));
    peers.map(|(_, addr)| host_of(addr).to_owned()).collect()
}

fn health_of_nodes(here: &str, all: &[NodeSnapshot]) -> Html {
    let rows = all.iter().map(|node| {
        let (how, said) = match node.says {
            Says::Well => (Stands::Well, "well"),
            Says::NoMasterKey => (Stands::Badly, "no master key"),
            Says::Nothing => (Stands::Badly, "no answer"),
            Says::NotAsked => (Stands::Unknown, "not asked yet"),
        };
        let mut name = text(&node.address);
        if node.address == here {
            name.push(Html::fixed(" (this node)"));
        }
        let mut stands = Html::stands(how, said);
        let ago = node.fetched_at.elapsed().as_secs();
        if ago > 0 {
            stands.push(text(format!(", {ago} s ago")));
        }
        let mut row = vec![name, stands];
        // What it said before it fell silent is old.
        let figures = node.figures.as_ref().filter(|_| node.says != Says::Nothing);
        let Some(figures) = figures else {
            row.extend(vec![text("-"); 5]);
            return row;
        };
        let of = &figures.summary;
        let room = metadata_room(&figures.metrics_text);
        row.extend([
            text(of.gateway_requests),
            text(bytes(of.chunk_write_bytes)),
            text(bytes(of.chunk_read_bytes)),
            Html::full(of.storage_used_bytes, of.storage_total_bytes),
            Html::full(room.used, room.total),
        ]);
        row
    });
    let heads = [
        "Node",
        "State",
        "Requests since it started",
        "Written",
        "Read",
        "Data devices",
        "Disk of the metadata",
    ];
    Html::table(&heads, rows.collect(), "No node has been asked yet.")
}

async fn events(look: &Look<'_>) -> Html {
    let seen = look.ui.node.diagnostics.read().await;
    let all = seen.events.query(None, None, 3.0);
    let rows = all.into_iter().rev().take(LAST).map(|event| {
        let how = match event.severity {
            Severity::Info => Html::text("note"),
            Severity::Warning => Html::stands(Stands::Watch, "look at it"),
            Severity::Error | Severity::Critical => Html::stands(Stands::Badly, "bad"),
        };
        vec![
            text(when(event.timestamp_ms)),
            how,
            text(&event.source),
            text(&event.message),
        ]
    });
    let none = "No node has changed its state as this node saw it.";
    Html::table(&["When", "How", "Where", "What"], rows.collect(), none)
}

// --- Nodes and drains ---

async fn nodes(look: &Look<'_>) -> Html {
    let state = match look.control().await {
        Ok(Some(state)) => state,
        Ok(None) => {
            return Html::sentence("This server is alone. There is no other node to drain it to.")
        }
        Err(why) => return look.not_known("Which nodes drain", &why).await,
    };
    let (draining, evicted) = (state.draining_nodes().await, state.evicted_nodes().await);
    let shards = look.shards().await;
    look.ui.node.see_this_node().await;
    let said = look.ui.node.aggregator.said().await;
    let peers = look.ui.node.node_info.raft_peers.iter();
    let known: Vec<u64> = peers.map(|(id, _)| *id).collect();
    let mut all: BTreeSet<u64> = known.iter().copied().collect();
    all.extend(draining.iter().chain(&evicted).map(|node| node.0));

    let rows = all.into_iter().map(|id| {
        let node = NodeId(id);
        let on_it = shards.as_ref().ok().map(|shards| {
            let name = format!("node-{id}");
            shards
                .iter()
                .filter(|shard| shard.members.contains(&name))
                .count()
        });
        let (how, next) = if evicted.contains(&node) {
            (Html::text("out for good"), Html::text("-"))
        } else if draining.contains(&node) {
            let how = Html::stands(Stands::Watch, "drains").and(trouble(said.get(&id)));
            (how, drain_goes_on(&known, &draining, id))
        } else {
            let how = match said.get(&id) {
                Some(Says::Well) => Html::stands(Stands::Well, "in"),
                said => text("in").and(trouble(said)),
            };
            (how, Html::text("-"))
        };
        let on_it = on_it.map_or_else(|| text("not known"), text);
        vec![look.node(id, &format!("Node {id}")), how, on_it, next]
    });
    let heads = [
        "Node",
        "State",
        "Shards that it votes in",
        "What comes next",
    ];
    let mut page = Html::heading("Nodes");
    page.push(Html::table(&heads, rows.collect(), "There is no node."));
    match &shards {
        Ok(_) => page.push(Html::sentence(
            "Counted are the shards that are on this node too. Whether a node answers is what this \
             node heard last.",
        )),
        Err(why) => page.push(look.not_known("Which shards are where", why).await),
    }
    page.push(to_do("To take a node out:", commands::DRAIN));
    page.push(Html::heading("Nodes to be forced out"));
    page.push(forced(look).await);
    page
}

/// What is not well with a node, by what it has said last, if it is known to have said anything.
fn trouble(said: Option<&Says>) -> Html {
    let (how, what) = match said {
        Some(Says::Well) => return Html::default(),
        Some(Says::NoMasterKey) => (Stands::Badly, "has no master key, and serves no data"),
        Some(Says::Nothing) => (Stands::Badly, "does not answer"),
        Some(Says::NotAsked) => (Stands::Unknown, "has not been asked yet"),
        None => (Stands::Unknown, "not known whether it answers"),
    };
    Html::fixed(" ").and(Html::stands(how, what))
}

fn drain_goes_on(nodes: &[u64], draining: &BTreeSet<NodeId>, id: u64) -> Html {
    let (others, needed) = crate::storage_admin::drains::who_takes_over(nodes, draining, id);
    let cancel = commands::DRAIN_CANCEL.replace("<node>", &id.to_string());
    let cancel = to_do("To keep it after all:", &cancel);
    let said = if others < needed {
        let why = format!(
            "It cannot go on: {needed} other nodes have to take what it has, and {others} can. Add \
             a node, or let another one stay."
        );
        Html::stands(Stands::Badly, why)
    } else {
        text("Its shards and its data move to the other nodes. Then it is out for good.")
    };
    said.and(cancel)
}

async fn forced(look: &Look<'_>) -> Html {
    let ask = Rpc::Storage("ListForcedRemovals");
    let all = match look.request(ask, pb::ListForcedRemovalsRequest {}) {
        Ok(ask) => look.services.storage.list_forced_removals(ask).await,
        Err(why) => Err(why),
    };
    match all {
        Ok(all) => table_of_forced(&all.into_inner().requests),
        Err(why) => look.not_known("Who is to be forced out", &why).await,
    }
}

fn table_of_forced(all: &[pb::ForcedRemovalInfo]) -> Html {
    let rows = all.iter().map(|one| {
        let number = one.number.to_string();
        let stands = if one.approved_by.is_empty() {
            let refuse = commands::FORCE_REFUSE.replace("<request>", &number);
            let approve = commands::FORCE_APPROVE.replace("<request>", &number);
            Html::stands(Stands::Watch, "waits for a second cluster admin")
                .and(to_do("To approve it:", &approve))
                .and(to_do("To refuse it:", &refuse))
        } else {
            let by = format!(
                "approved by {} at {}",
                one.approved_by,
                when(one.approved_ms)
            );
            Html::stands(Stands::Watch, by)
        };
        let shards = format!(
            "{} shards, {} of them lose their majority for good",
            one.shards.len() + one.beyond_help.len(),
            one.beyond_help.len()
        );
        vec![
            text(&number),
            text(format!("Node {}", one.node_id)),
            text(&one.reason),
            text(format!("{} at {}", one.proposed_by, when(one.proposed_ms))),
            stands,
            text(shards),
            text(when(one.until_ms)),
        ]
    });
    let heads = [
        "Request", "Node", "Why", "Asked by", "State", "Takes", "Ends",
    ];
    let table = Html::table(&heads, rows.collect(), "No node is to be forced out.");
    let what = "For a dead node that a drain cannot take out. Acknowledged writes can be lost:";
    table.and(to_do(what, commands::DRAIN_FORCE))
}

// --- Devices and pools ---

async fn devices(look: &Look<'_>) -> Html {
    let here = look.ui.node.node_info.node_id;
    let mut page = Html::sentence(format!(
        "Each node has its own devices and pools. These are those of node {here}."
    ));
    let others = look.ui.node.node_info.raft_peers.iter();
    let others = others.filter(|(id, _)| *id != here);
    let others: Vec<_> = others
        .map(|(id, _)| look.node(*id, &format!("Node {id}")).and(Html::fixed(" ")))
        .collect();
    if !others.is_empty() {
        let others = Html::fixed("The others: ").and(others.into_iter().collect());
        page.push(Html::within("p", "", others));
    }
    page.push(Html::heading("Devices"));
    page.push(list_of_devices(look).await);
    page.push(Html::heading("Pools"));
    page.push(pools(look).await);
    page.push(Html::heading("Repairs"));
    page.push(repairs(look).await);
    page
}

async fn list_of_devices(look: &Look<'_>) -> Html {
    let ask = Rpc::Storage("ListDevices");
    let all = match look.request(ask, pb::ListDevicesRequest::default()) {
        Ok(ask) => look.services.storage.list_devices(ask).await,
        Err(why) => Err(why),
    };
    match all {
        Ok(all) => table_of_devices(&all.into_inner().devices),
        Err(why) => look.not_known("The devices of this node", &why).await,
    }
}

fn table_of_devices(all: &[pb::DeviceInfo]) -> Html {
    let rows = all.iter().map(|device| {
        vec![
            text(&device.device_id),
            state_of(device),
            or_dash(&device.device_class),
            Html::full(device.used_bytes, device.capacity_bytes),
            text(bytes(device.capacity_bytes)),
            or_dash(&device.path),
            or_dash(&device.serial),
        ]
    });
    let heads = [
        "Device",
        "State",
        "Kind",
        "Full",
        "Size",
        "Path",
        "Serial number",
    ];
    let none = "This node has no data devices of its own.";
    let table = Html::table(&heads, rows.collect(), none);
    if all.is_empty() {
        return table;
    }
    table
        .and(to_do("To empty one:", commands::DEVICE_EVACUATE))
        .and(to_do("To give an empty one up:", commands::DEVICE_REMOVE))
}

fn state_of(device: &pb::DeviceInfo) -> Html {
    let said = match device.state.as_str() {
        "healthy" => return Html::stands(Stands::Well, "well"),
        "failed" => return Html::stands(Stands::Badly, "not there"),
        "evacuating" => format!("is emptied, {} % done", device.evacuation_pct),
        // `removed`, and whatever a later version says.
        other => return text(other),
    };
    let mut all = Html::stands(Stands::Watch, said);
    let Some(how) = &device.evacuation else {
        return all;
    };
    if !how.problem.is_empty() {
        let why = format!("It does not go on: {}", how.problem);
        all.push(Html::within("p", "", Html::stands(Stands::Badly, why)));
    }
    for (count, what) in [
        (how.lost, "are on no node that answers"),
        (
            how.waits_for_repair,
            "cannot be read here and wait for a repair",
        ),
        (how.held, "stay because of a retention hold"),
        (how.not_asked_for, "belong to no object and go after a day"),
    ] {
        if count > 0 {
            all.push(Html::sentence(format!("{count} {what}.")));
        }
    }
    let cancel = commands::DEVICE_CANCEL.replace("<device>", &device.device_id);
    all.and(to_do("To stop that:", &cancel))
}

async fn pools(look: &Look<'_>) -> Html {
    let all = match look.request(Rpc::Storage("ListPools"), pb::ListPoolsRequest {}) {
        Ok(ask) => look.services.storage.list_pools(ask).await,
        Err(why) => Err(why),
    };
    match all {
        Ok(all) => table_of_pools(&all.into_inner().pools),
        Err(why) => look.not_known("The pools of this node", &why).await,
    }
}

fn table_of_pools(all: &[pb::PoolInfo]) -> Html {
    let rows = all.iter().map(|pool| {
        let kept = match pool.durability_kind.as_str() {
            "replication" => format!("{} copies", pool.replication_copies),
            "erasure_coding" => format!(
                "{} parts of data and {} to repair them",
                pool.ec_data_shards, pool.ec_parity_shards
            ),
            other => other.to_owned(),
        };
        vec![
            text(&pool.pool_name),
            or_dash(&pool.role),
            text(kept),
            Html::full(pool.used_bytes, pool.capacity_bytes),
            text(bytes(pool.capacity_bytes)),
            text(pool.device_count),
        ]
    });
    let heads = ["Pool", "Takes", "Keeps", "Full", "Size", "Devices"];
    Html::table(&heads, rows.collect(), "This node has no pools.")
}

async fn repairs(look: &Look<'_>) -> Html {
    let limit = u32::try_from(LAST).unwrap_or(u32::MAX);
    let all = match look.request(
        Rpc::Storage("ListRepairs"),
        pb::ListRepairsRequest { limit },
    ) {
        Ok(ask) => look.services.storage.list_repairs(ask).await,
        Err(why) => Err(why),
    };
    match all {
        Ok(all) => table_of_repairs(&all.into_inner().repairs),
        Err(why) => look.not_known("The repairs of this node", &why).await,
    }
}

fn table_of_repairs(all: &[pb::RepairRecord]) -> Html {
    let time = |said: &str| {
        let ms = said.strip_prefix("ms:").and_then(|ms| ms.parse().ok());
        text(ms.map_or_else(|| "-".to_owned(), when))
    };
    let rows = all.iter().map(|one| {
        let how = match one.state.as_str() {
            "succeeded" => Html::stands(Stands::Well, "done"),
            "failed" => Html::stands(Stands::Badly, "failed"),
            _ => Html::stands(Stands::Watch, "goes on"),
        };
        vec![
            text(&one.chunk_id_hex),
            how,
            text(&one.trigger),
            time(&one.started_at),
            time(&one.finished_at),
            or_dash(&one.detail),
        ]
    });
    let heads = ["Chunk", "State", "Because of", "Began", "Ended", "More"];
    let none = "This node has repaired nothing since it started.";
    let what = "To have this node look for lost copies now:";
    Html::table(&heads, rows.collect(), none).and(to_do(what, commands::SCRUB))
}

// --- Shards ---

/// The first four bytes of the end of a range of keys.
fn key(of: &[u8]) -> String {
    let bytes: Vec<_> = of
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    bytes.concat()
}

async fn shards(look: &Look<'_>) -> Html {
    let here = look.ui.node.node_info.node_id;
    let mut page = Html::heading(format!("Shards on node {here}"));
    match look.shards().await {
        Ok(all) => page.push(table_of_shards(&all)),
        Err(why) => page.push(look.not_known("The shards of this node", &why).await),
    }
    page.push(to_do("To split one in the middle:", commands::SHARD_SPLIT));
    page.push(to_do("To merge two neighbours:", commands::SHARD_MERGE));
    page.push(Html::heading("Splits and merges by themselves"));
    page.push(by_itself(look).await);
    page.push(Html::heading("Maintenance"));
    page.push(match look.maintenance().await {
        Ok(mode) => in_maintenance(&mode),
        Err(why) => look.not_known("What is in maintenance", &why).await,
    });
    page
}

fn table_of_shards(all: &[pb::AdminShardInfo]) -> Html {
    let rows = all.iter().take(ROWS).map(|shard| {
        let leader = if shard.leader_node.is_empty() {
            Html::stands(Stands::Unknown, "not known here")
        } else {
            text(&shard.leader_node)
        };
        let range = match (key(&shard.range_start), key(&shard.range_end)) {
            (from, _) if from.is_empty() => text("-"),
            (from, to) => text(format!("{from}… to {to}…")),
        };
        // Whether it takes writes is more than that: one that is being retired does not.
        let maintenance = match (shard.maintenance, shard.leader_node.is_empty()) {
            (true, _) => Html::stands(Stands::Watch, "in maintenance"),
            (false, false) => Html::text("no"),
            (false, true) => Html::stands(Stands::Unknown, "not known"),
        };
        vec![
            text(&shard.shard_id),
            text(&shard.tenant_id),
            range,
            leader,
            text(shard.members.join(", ")),
            text(shard.entry_count),
            maintenance,
        ]
    });
    let heads = [
        "Shard",
        "Tenant",
        "Keys",
        "Leader",
        "Who votes",
        "Entries in the log",
        "Maintenance",
    ];
    let none = "No shard is on this node.";
    Html::table(&heads, rows.collect(), none).and(cut(all.len()))
}

async fn by_itself(look: &Look<'_>) -> Html {
    let ask = Rpc::Storage("GetSplitsByItself");
    let set = match look.request(ask, pb::GetSplitsByItselfRequest {}) {
        Ok(ask) => look.services.storage.get_splits_by_itself(ask).await,
        Err(why) => Err(why),
    };
    let set = match set {
        Ok(set) => set.into_inner(),
        Err(why) => {
            let what = "Whether shards are split and merged by themselves";
            return look.not_known(what, &why).await;
        }
    };
    if !set.on {
        return Html::sentence("Switched off: no shard is split or merged by itself.")
            .and(to_do("To switch it on:", commands::BY_ITSELF));
    }
    let split = format!(
        "A shard is split once it has {} objects, or {} of small ones, or its log takes in {} in a \
         second.",
        set.objects,
        bytes(set.bytes),
        bytes(set.writes)
    );
    let merged = match set.merges_below_pct {
        0 => "None are merged.".to_owned(),
        percent => format!(
            "Two neighbours are merged after {} hours in which they had less than {percent} % of \
             that together.",
            set.merges_after_hours
        ),
    };
    Html::sentence(split)
        .and(Html::sentence(merged))
        .and(to_do("To change a limit:", commands::LIMITS))
}

fn in_maintenance(mode: &pb::MaintenanceMode) -> Html {
    let Some(what) = maintenance_alert(mode) else {
        return Html::sentence("Nothing is in maintenance.").and(to_do(
            "To have the whole cluster take no writes:",
            commands::MAINTENANCE_ON,
        ));
    };
    let mut all = Html::within("p", "", what);
    let shards = mode.shard_ids.iter().take(ROWS);
    for shard in shards {
        let off = commands::SHARD_MAINTENANCE_OFF.replace("<shard>", shard);
        all.push(to_do("To end it for one shard:", &off));
    }
    if mode.cluster {
        all.push(to_do("To end it:", commands::MAINTENANCE_OFF));
    }
    let rows = mode.nodes.iter().map(|node| {
        let how = match &node.says {
            None => Html::stands(Stands::Unknown, "does not answer"),
            Some(says) if !says.same => Html::stands(Stands::Watch, "does not go by it yet"),
            Some(says) if says.writes => {
                Html::stands(Stands::Watch, "a write that began before still goes on")
            }
            Some(says) if says.unstored_bytes > 0 => {
                let left = format!("has {} still to store", bytes(says.unstored_bytes));
                Html::stands(Stands::Watch, left)
            }
            Some(_) => Html::stands(Stands::Well, "done: all is stored"),
        };
        vec![text(format!("Node {}", node.node_id)), how]
    });
    all.and(Html::table(
        &["Node", "State"],
        rows.collect(),
        "No node has said anything.",
    ))
}

// --- Tenants and quotas ---

async fn tenants(look: &Look<'_>) -> Html {
    let asked = match look.request(
        Rpc::Control("ListOrganizations"),
        pb::ListOrganizationsRequest {},
    ) {
        Ok(ask) => look.services.control.list_organizations(ask).await,
        Err(why) => Err(why),
    };
    let organizations = match asked {
        Ok(all) => all.into_inner().organizations,
        Err(why) => return look.not_known("The tenants", &why).await,
    };
    let asked = match look.request(
        Rpc::Control("ListQuotaCeilings"),
        pb::ListQuotaCeilingsRequest {},
    ) {
        Ok(ask) => look.services.control.list_quota_ceilings(ask).await,
        Err(why) => Err(why),
    };
    let ceilings = match asked {
        Ok(all) => Ok(all.into_inner().ceilings),
        Err(why) => Err(look.not_known("The ceilings", &why).await),
    };
    table_of_tenants(organizations, ceilings)
}

fn table_of_tenants(
    organizations: Vec<pb::Organization>,
    ceilings: Result<Vec<pb::QuotaCeiling>, Html>,
) -> Html {
    let id = |org: Option<pb::OrgId>| org.unwrap_or_default().value;
    let mut all: BTreeMap<String, (pb::Organization, Option<pb::Quota>)> = BTreeMap::new();
    for mut organization in organizations {
        let org = id(organization.org_id.take());
        all.insert(org, (organization, None));
    }
    let (ceilings, not_known) = match ceilings {
        Ok(ceilings) => (ceilings, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    for ceiling in ceilings {
        all.entry(id(ceiling.org_id)).or_default().1 = ceiling.quota;
    }
    let count = all.len();
    let limit = |of: Option<u64>, shown: fn(u64) -> String| match (of, &not_known) {
        (Some(most), _) => text(shown(most)),
        (None, None) => text("no limit"),
        (None, Some(_)) => text("not known"),
    };
    let rows = all.into_iter().take(ROWS).map(|(org, (named, quota))| {
        let quota = quota.unwrap_or_default();
        let tags = named.compliance_tags().map(|tag| match tag {
            pb::ComplianceTag::Hipaa => "HIPAA",
            pb::ComplianceTag::Gdpr => "GDPR",
            pb::ComplianceTag::Revfadp => "revFADP",
            pb::ComplianceTag::SwissResidency => "Swiss residency",
            pb::ComplianceTag::Unspecified => "another",
        });
        let tags: Vec<_> = tags.collect();
        vec![
            text(org),
            or_dash(&named.name),
            or_dash(&tags.join(", ")),
            limit(quota.capacity_bytes, bytes),
            limit(quota.iops, |n| n.to_string()),
            limit(quota.metadata_ops_per_sec, |n| n.to_string()),
        ]
    });
    let heads = [
        "Tenant",
        "Name",
        "Tags",
        "May store",
        "Data operations a second",
        "Metadata operations a second",
    ];
    let none = "No tenant has a name, a tag or a ceiling here. A tenant works without.";
    let mut page = Html::heading("Tenants");
    page.push(Html::table(&heads, rows.collect(), none));
    page.push(cut(count));
    page.push(not_known.unwrap_or_default());
    page.push(to_do(
        "How much of that a tenant uses is for its own admin to see:",
        commands::QUOTA_SHOW,
    ));
    page.push(to_do("To set a ceiling:", commands::QUOTA_SET));
    page.push(to_do("To enter a tenant:", commands::CREATE_ORG));
    page
}

// --- Keys ---

async fn keys(look: &Look<'_>) -> Html {
    let state = &look.ui.node;
    let here = state.node_info.node_id;
    let Some(ring) = state.master_keys.load_full() else {
        let why = format!("Node {here} has no system master key yet, and serves no data.");
        return Html::within("p", "", Html::stands(Stands::Badly, why));
    };
    let current = ring.current_epoch();
    let epochs = ring.epochs();
    let rows = epochs.iter().rev().map(|epoch| {
        let how = if *epoch == current {
            Html::stands(Stands::Well, "new data is sealed with it")
        } else {
            text("old data may need it")
        };
        vec![text(epoch.0), how]
    });
    let mut page = Html::heading(format!("System master keys that node {here} has"));
    let heads = ["Epoch", "State"];
    page.push(Html::table(&heads, rows.collect(), "None."));
    page.push(to_do("To begin a new epoch:", commands::KEYS_ROTATE));
    page.push(Html::heading("Old epochs being retired"));
    page.push(retirement(&state.key_status.json().await));
    page
}

/// From what `kiseki-admin keys status` is given too.
fn retirement(said: &serde_json::Value) -> Html {
    if said.is_null() {
        return Html::sentence("None.").and(to_do(
            "To seal again what is under old epochs:",
            commands::KEYS_RETIRE,
        ));
    }
    let word = |name: &str| said[name].as_str().unwrap_or("-").to_owned();
    let number = |name: &str| said[name].as_u64().unwrap_or(0);
    let what = format!(
        "All up to epoch {}, asked for by {} at {}: {}",
        number("up_to"),
        word("by"),
        when(number("asked_at_ms")),
        word("reason")
    );
    let mut all = Html::sentence(what);
    if let Some(heard) = said["heard_at_ms"].as_u64() {
        let heard = when(heard);
        all.push(Html::sentence(format!(
            "This is what the keyservers said at {heard}."
        )));
    }
    if said["through"].as_bool() == Some(true) {
        let id = word("id");
        let destroy = commands::KEYS_DESTROY.replace("<id>", &id);
        let done = Html::stands(Stands::Well, "Nothing needs them any more.");
        all.push(Html::within("p", "", done));
        all.push(to_do("To destroy them, for good:", &destroy));
    } else if let Some(why) = said["why"].as_str() {
        let why = format!("How far it is, is not known: {why}");
        all.push(Html::within("p", "", Html::stands(Stands::Unknown, why)));
    } else if said["waits_for_words_only"].as_bool() == Some(true) {
        all.push(Html::sentence(
            "Nothing is left. It waits until every node has said so for long enough.",
        ));
    }
    let nodes = said["nodes"].as_array().cloned().unwrap_or_default();
    if nodes.is_empty() {
        return all;
    }
    let rows = nodes.iter().map(|node| {
        let of = |name: &str| node[name].as_u64();
        let left = [
            (of("chunk_parts"), "parts of chunks"),
            (of("slab_parts"), "parts of slabs"),
            (of("small_objects"), "small objects"),
            (of("logs"), "logs"),
            (of("closed_shards"), "closed shards"),
        ];
        let left = left.into_iter().filter_map(|(count, what)| {
            let count = count.filter(|count| *count > 0)?;
            Some(format!("{count} {what}"))
        });
        let left: Vec<_> = left.collect();
        let mut state = text(node["state"].as_str().unwrap_or("-"));
        if node["not_all_known"].as_bool() == Some(true) {
            let more = Html::stands(Stands::Unknown, "not all of it is known");
            state = state.and(Html::fixed(" ")).and(more);
        }
        vec![
            text(format!("Node {}", of("node_id").unwrap_or(0))),
            state,
            or_dash(&left.join(", ")),
        ]
    });
    let heads = ["Node", "State", "What is left"];
    all.and(Html::table(&heads, rows.collect(), "No node has said."))
}

// --- Audit ---

async fn audit(look: &Look<'_>) -> Html {
    let mut page = Html::heading("The system's own records");
    page.push(system_records(look));
    page.push(Html::heading("Records that wait for a tenant's receiver"));
    page.push(waiting(look).await);
    page.push(Html::heading("How long records are kept"));
    page.push(limits(look).await);
    page
}

/// Those of no tenant. A tenant's are its own (`I-A3`).
fn system_records(look: &Look<'_>) -> Html {
    let Some(audit) = &look.ui.node.audit else {
        return Html::sentence("This server keeps no audit log.");
    };
    let last = u64::try_from(LAST).unwrap_or(u64::MAX);
    let from = audit.tip(None).0.saturating_sub(last - 1).max(1);
    let (events, gone) = audit.query_told(&kiseki_audit::AuditQuery {
        tenant_id: None,
        from: SequenceNumber(from),
        limit: LAST,
        event_type: None,
    });
    let rows = events.iter().rev().map(|event| {
        vec![
            text(event.sequence.0),
            text(when(event.timestamp.wall.millis_since_epoch)),
            text(format!("{:?}", event.event_type)),
            text(&event.actor),
            text(without_a_bucket(&event.description)),
        ]
    });
    let heads = ["Number", "When", "Kind", "Who", "What"];
    let none = "There are none that this node knows of.";
    let table = Html::table(&heads, rows.collect(), none);
    let told = format!(
        "These are the last {LAST} at most, as this node has them. A tenant's records are for its \
         own admin."
    );
    table.and(Html::sentence(told)).and(removed_before(gone))
}

/// `I-T4`: a bucket's name is its tenant's. Records of holds had it until 2027-01-02.
fn without_a_bucket(said: &str) -> String {
    const ON: &str = " on namespace ";
    let of_hold = ["SetRetentionHold ", "ReleaseRetentionHold "];
    let Some((before, after)) = said.split_once(ON) else {
        return said.to_owned();
    };
    if !of_hold.iter().any(|begins| said.starts_with(begins)) {
        return said.to_owned();
    }
    let ends = [" (ttl ", ": "].iter().filter_map(|end| after.find(end));
    let (name, rest) = after.split_at(ends.min().unwrap_or(after.len()));
    if uuid::Uuid::parse_str(name).is_ok() {
        return said.to_owned();
    }
    format!("{before} on {}{rest}", crate::control_audit::A_BUCKET)
}

/// `I-A8`: who finds nothing must not think that nothing happened. 0: nothing was removed.
fn removed_before(ms: u64) -> Html {
    if ms == 0 {
        return Html::default();
    }
    let said = format!(
        "What was recorded before {} may have been removed.",
        when(ms)
    );
    Html::sentence(said)
}

async fn waiting(look: &Look<'_>) -> Html {
    let asked = match look.request(
        Rpc::Control("ListWaitingRecords"),
        pb::ListWaitingRecordsRequest {},
    ) {
        Ok(ask) => look.services.control.list_waiting_records(ask).await,
        Err(why) => Err(why),
    };
    let all = match asked {
        Ok(all) => all.into_inner().waiting,
        Err(why) => return look.not_known("What waits", &why).await,
    };
    let rows = all.into_iter().take(ROWS).map(|one| {
        vec![
            text(one.tenant_id.unwrap_or_default().value),
            text(bytes(one.bytes)),
            text(when(one.since_ms)),
        ]
    });
    let heads = ["Tenant", "How much", "Since"];
    Html::table(&heads, rows.collect(), "No records wait.")
}

async fn limits(look: &Look<'_>) -> Html {
    let asked = match look.request(
        Rpc::Control("GetRecordLimits"),
        pb::GetRecordLimitsRequest {},
    ) {
        Ok(ask) => look.services.control.get_record_limits(ask).await,
        Err(why) => Err(why),
    };
    let all = match asked {
        Ok(all) => all.into_inner().limits,
        Err(why) => return look.not_known("How long records are kept", &why).await,
    };
    let days = |ms: Option<u64>| {
        let days = ms.map(|ms| ms / kiseki_audit::operations::limits::DAY_MS);
        days.map_or_else(|| text("-"), |days| text(format!("{days} days")))
    };
    let rows = all.iter().map(|of| {
        let whose = of.node_id.map_or_else(
            || "every node without limits of its own".to_owned(),
            |node| format!("Node {node}"),
        );
        let share = of.share_ppm.map_or_else(
            || "-".to_owned(),
            |ppm| format!("{}.{} % of it", ppm / 10_000, ppm / 1000 % 10),
        );
        vec![
            text(whose),
            days(of.kept_ms),
            text(share),
            days(of.events_kept_ms),
        ]
    });
    let heads = [
        "Where",
        "Records of operations",
        "On how much of a node",
        "The audit log's own",
    ];
    let none = "Nobody has set a limit.";
    Html::table(&heads, rows.collect(), none).and(to_do("To change that:", commands::RECORD_LIMITS))
}

// --- Holds ---

async fn holds(look: &Look<'_>) -> Html {
    let asked = match look.request(
        Rpc::Control("ListRetentionHolds"),
        pb::ListRetentionHoldsRequest {},
    ) {
        Ok(ask) => look.services.control.list_retention_holds(ask).await,
        Err(why) => Err(why),
    };
    match asked {
        Ok(all) => table_of_holds(&all.into_inner().holds),
        Err(why) => look.not_known("The retention holds", &why).await,
    }
}

fn table_of_holds(all: &[pb::KnownRetentionHold]) -> Html {
    let mut named = false;
    let rows = all.iter().take(ROWS).map(|hold| {
        let of = match &hold.scope {
            Some(Scope::OrgId(org)) => format!("tenant {}", org.value),
            // An id says nothing. What a tenant calls its bucket is the tenant's (`I-T4`).
            Some(Scope::Namespace(id)) if uuid::Uuid::parse_str(id).is_ok() => {
                format!("bucket {id}")
            }
            Some(Scope::Namespace(_)) => {
                named = true;
                "one bucket, by its name".to_owned()
            }
            None => "-".to_owned(),
        };
        let (id, set) = if hold.hold_id.is_empty() {
            (text("made by the HIPAA tag"), text("-"))
        } else {
            (text(&hold.hold_id), text(when(hold.set_ms)))
        };
        vec![id, text(of), set]
    });
    let rows = rows.collect();
    let none = "There are no retention holds.";
    let mut page = Html::heading("Retention holds");
    page.push(Html::table(
        &["Hold", "Keeps the data of", "Set at"],
        rows,
        none,
    ));
    page.push(cut(all.len()));
    if named {
        page.push(to_do(
            "This page shows no names of buckets:",
            commands::HOLDS,
        ));
    }
    page.push(to_do("To set one:", commands::HOLD_SET));
    page.push(to_do("To release one:", commands::HOLD_RELEASE));
    page
}

#[cfg(test)]
mod tests;
