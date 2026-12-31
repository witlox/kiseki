//! `kiseki-admin maintenance`: the cluster or one shard takes no new writes (`I-O6`; ADR-025), for a
//! cluster admin.

use std::time::{Duration, Instant};

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient;
use pb::storage_admin_service_client::StorageAdminServiceClient;

use super::{on_control_leader, ServerFlags, ServerTarget, RESET, YELLOW};

/// So long `on` waits until every node has stored what it took.
const WAIT: Duration = Duration::from_secs(150);

const TAKES: &str =
    "maintenance takes `on`, `off` (both with `--shard ID` for one shard) or `show`";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Show,
    Turn { on: bool, shard: Option<String> },
}

/// The words after `maintenance`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut shard = None;
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--shard" {
            i += 1;
            let id = rest.get(i).ok_or("--shard needs the id of a shard")?;
            if shard.replace(id.clone()).is_some() {
                return Err("--shard is there twice".into());
            }
        } else if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown maintenance option: {}", rest[i]));
        }
        i += 1;
    }
    let step = match (&words[..], shard) {
        (["show"], None) => Step::Show,
        ([turn @ ("on" | "off")], shard) => Step::Turn {
            on: *turn == "on",
            shard,
        },
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("maintenance")?))
}

/// What one node says, and whether it is done with what it took before. While only shards are in
/// maintenance the node's files can be of others, which go on.
fn node(node: &pb::NodeMaintenance, cluster: bool) -> (String, bool) {
    let Some(says) = &node.says else {
        return ("does not answer".into(), false);
    };
    if !says.same {
        return ("does not go by it yet".into(), false);
    }
    let mut open = Vec::new();
    if says.writes {
        open.push("writes that it took before are on their way".to_owned());
    }
    if says.unstored_bytes > 0 {
        open.push(format!(
            "{} bytes of files are not stored yet",
            says.unstored_bytes
        ));
    }
    if open.is_empty() {
        ("all that it took is stored".into(), true)
    } else {
        (open.join(", "), !cluster && !says.writes)
    }
}

/// Whether something is in maintenance and every node is done.
fn is_done(got: &pb::MaintenanceMode) -> bool {
    let is_set = got.cluster || !got.shard_ids.is_empty();
    is_set && got.nodes.iter().all(|n| node(n, got.cluster).1)
}

fn look(control: &ServerTarget) -> Result<pb::MaintenanceMode, String> {
    on_control_leader(control, |channel| async move {
        let ask = pb::GetMaintenanceModeRequest {};
        let mut there = StorageAdminServiceClient::new(channel);
        Ok(there.get_maintenance_mode(ask).await?.into_inner())
    })
}

fn shown(got: &pb::MaintenanceMode, json: bool) -> String {
    let is_set = got.cluster || !got.shard_ids.is_empty();
    let is_done = is_done(got);
    if json {
        let nodes = got.nodes.iter().map(|node| {
            let says = node.says.as_ref().map(|says| {
                serde_json::json!({
                    "same": says.same,
                    "writes": says.writes,
                    "unstored_bytes": says.unstored_bytes,
                })
            });
            serde_json::json!({"node_id": node.node_id, "says": says})
        });
        let nodes: Vec<_> = nodes.collect();
        return serde_json::json!({
            "cluster": got.cluster,
            "shards": got.shard_ids,
            "done": is_done,
            "nodes": nodes,
        })
        .to_string();
    }
    if !is_set {
        return "nothing is in maintenance\n".into();
    }
    let mut lines = Vec::new();
    if got.cluster {
        lines.push("the cluster is in maintenance".to_owned());
    }
    lines.extend(
        got.shard_ids
            .iter()
            .map(|s| format!("shard {s} is in maintenance")),
    );
    lines.extend(
        got.nodes
            .iter()
            .map(|n| format!("  node {}: {}", n.node_id, node(n, got.cluster).0)),
    );
    let holds = |n: &pb::NodeMaintenance| n.says.as_ref().is_some_and(|s| s.unstored_bytes > 0);
    lines.push(if is_done && got.nodes.iter().any(holds) {
        "no write is on its way; the files that are not stored yet can be of this shard, and go into it".into()
    } else if is_done {
        "every node has stored what it took".into()
    } else {
        format!("{YELLOW}not every node has stored what it took: look again{RESET}")
    });
    lines.join("\n") + "\n"
}

/// Show or set it, as the cluster admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Show => Ok(shown(&look(control)?, json)),
        Step::Turn { on, shard } => {
            on_control_leader(control, |channel| async move {
                if let Some(shard_id) = shard.clone() {
                    let enabled = *on;
                    let ask = pb::SetShardMaintenanceRequest { shard_id, enabled };
                    let mut there = StorageAdminServiceClient::new(channel);
                    there.set_shard_maintenance(ask).await?;
                } else {
                    let ask = pb::SetMaintenanceModeRequest {
                        scope: Some(pb::set_maintenance_mode_request::Scope::ClusterWide(true)),
                        enabled: *on,
                    };
                    ControlServiceClient::new(channel)
                        .set_maintenance_mode(ask)
                        .await?;
                }
                Ok(())
            })?;
            if *on {
                let until = Instant::now() + WAIT;
                let set = "it is set, but what the nodes say cannot be told";
                loop {
                    let now = look(control).map_err(|e| format!("{set}: {e}"))?;
                    if is_done(&now) {
                        return Ok(shown(&now, json));
                    }
                    if Instant::now() >= until {
                        return Err(format!(
                            "it is set, but not in force yet\n{}",
                            shown(&now, json)
                        ));
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            let ended = "it is ended, but whether anything else is set cannot be told";
            let now = look(control).map_err(|e| format!("{ended}: {e}"))?;
            Ok(shown(&now, json))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(words: &[&str]) -> Result<Step, String> {
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(step, _)| step)
    }

    #[test]
    fn the_words_say_what_to_do() {
        assert_eq!(asked(&["show"]), Ok(Step::Show));
        for (word, on) in [("on", true), ("off", false)] {
            let shard = None;
            assert_eq!(asked(&[word]), Ok(Step::Turn { on, shard }));
            let shard = Some("s1".to_owned());
            let one = asked(&[word, "--shard", "s1"]);
            assert_eq!(one, Ok(Step::Turn { on, shard }));
        }
        for wrong in [
            &[][..],
            &["true"],
            &["on", "off"],
            &["show", "--shard", "s1"],
            &["on", "--shard", "s1", "--shard", "s2"],
            &["on", "--all"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    /// It is done only when every node says so.
    #[test]
    fn what_every_node_says_is_shown() {
        let says = |same, writes, unstored_bytes| {
            Some(pb::MarksMaintenanceResponse {
                same,
                writes,
                unstored_bytes,
            })
        };
        let of = |others: &[Option<pb::MarksMaintenanceResponse>]| {
            let all = std::iter::once(&says(true, false, 0))
                .chain(others)
                .copied()
                .collect::<Vec<_>>();
            let nodes = (1..)
                .zip(all)
                .map(|(node_id, says)| pb::NodeMaintenance { node_id, says });
            pb::MaintenanceMode {
                cluster: true,
                shard_ids: Vec::new(),
                nodes: nodes.collect(),
            }
        };
        let done = |got: &pb::MaintenanceMode| {
            let json: serde_json::Value = serde_json::from_str(&shown(got, true)).unwrap();
            json["done"].as_bool().unwrap()
        };
        assert!(done(&of(&[says(true, false, 0)])));
        assert!(shown(&of(&[]), false).contains("every node has stored"));
        for (open, said) in [
            (None, "node 2: does not answer"),
            (says(false, false, 0), "node 2: does not go by it yet"),
            (says(true, true, 0), "node 2: writes that it took before"),
            (says(true, false, 7), "node 2: 7 bytes of files"),
        ] {
            let got = of(&[open]);
            assert!(!done(&got), "{said}");
            let text = shown(&got, false);
            assert!(text.contains(said) && text.contains("look again"), "{text}");
        }
        // The files can be of a shard that goes on.
        let mut one = of(&[says(true, false, 7)]);
        one.cluster = false;
        one.shard_ids = vec!["s1".into()];
        let text = shown(&one, false);
        assert!(done(&one) && text.contains("7 bytes of files"));
        assert!(!text.contains("every node has stored") && text.contains("can be of this shard"));
        one.nodes[1].says = says(true, true, 0);
        assert!(!done(&one));

        let nothing = pb::MaintenanceMode::default();
        assert!(!done(&nothing));
        assert_eq!(shown(&nothing, false), "nothing is in maintenance\n");
    }
}
