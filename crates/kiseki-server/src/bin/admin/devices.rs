//! `kiseki-admin device`: the data devices of one node (ADR-050 rev 3). Each node has its own and
//! knows no others, so the node has to be named.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;
use serde_json::{json, Value};

use super::{format_bytes, on_one_node, said, ServerTarget, BOLD, RESET};

const TAKES: &str = "device takes `list`, `show <id>`, `evacuate <id> [--throughput MB]`, \
                     `cancel <id>` or `remove <id>`";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    List,
    Show(String),
    /// Move all that is on it to the others.
    Evacuate {
        id: String,
        /// 0: as fast as the node is tuned to.
        megabytes: u64,
    },
    /// It takes data again.
    Cancel(String),
    /// Give it up, if nothing is on it.
    Remove(String),
}

/// The words after `device`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    const THROUGHPUT: &str = "--throughput";
    let (words, options, flags) = said("device", rest, &[THROUGHPUT])?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let rate = options.get(THROUGHPUT);
    let step = match (words[..].as_ref(), rate) {
        (["list"], None) => Step::List,
        (["show", id], None) => Step::Show((*id).into()),
        (["cancel", id], None) => Step::Cancel((*id).into()),
        (["remove", id], None) => Step::Remove((*id).into()),
        (["evacuate", id], rate) => {
            let megabytes = rate.map(|rate| rate.parse::<u64>()).transpose();
            Step::Evacuate {
                id: (*id).into(),
                megabytes: megabytes
                    .map_err(|_| "--throughput takes MB a second")?
                    .unwrap_or(0),
            }
        }
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.one_node("device")?))
}

fn as_json(d: &pb::DeviceInfo) -> Value {
    let evacuation = d.evacuation.as_ref().map(|e| {
        json!({
            "moved_records": e.moved_records,
            "moved_bytes": e.moved_bytes,
            "waits_for_repair": e.waits_for_repair,
            "lost": e.lost,
            "held": e.held,
            "not_asked_for": e.not_asked_for,
            "problem": e.problem,
        })
    });
    json!({
        "node_id": d.node_id,
        "device_id": d.device_id,
        "state": d.state,
        "path": d.path,
        "resolved_path": d.resolved_path,
        "serial": d.serial,
        "device_class": d.device_class,
        "capacity_bytes": d.capacity_bytes,
        "used_bytes": d.used_bytes,
        "online": d.online,
        "evacuating": d.evacuating,
        "evacuation_pct": d.evacuation_pct,
        "evacuation": evacuation,
    })
}

fn table(all: &[pb::DeviceInfo]) -> String {
    if all.is_empty() {
        return "the node has no data devices\n".into();
    }
    let mut out = format!(
        "{BOLD}{:<36} {:<10} {:<9} {:>10} {:>10}  {}{RESET}\n",
        "DEVICE", "STATE", "CLASS", "USED", "SIZE", "PATH"
    );
    for d in all {
        let (used, size) = (format_bytes(d.used_bytes), format_bytes(d.capacity_bytes));
        let _ = writeln!(
            out,
            "{:<36} {:<10} {:<9} {used:>10} {size:>10}  {}",
            d.device_id, d.state, d.device_class, d.path
        );
    }
    out
}

/// One device, with what is on it.
fn one(d: &pb::DeviceInfo) -> String {
    let mut out = table(std::slice::from_ref(d));
    let (leads, serial) = (&d.resolved_path, &d.serial);
    let _ = writeln!(out, "  leads to {leads}, serial {serial}");
    let bytes = format_bytes(d.record_bytes);
    let _ = writeln!(out, "  {} copies and fragments on it, {bytes}", d.records);
    let Some(e) = &d.evacuation else {
        return out;
    };
    let _ = writeln!(
        out,
        "  evacuated to {} %: {} moved, {}",
        d.evacuation_pct,
        e.moved_records,
        format_bytes(e.moved_bytes)
    );
    for (count, what) in [
        (
            e.waits_for_repair,
            "cannot be read, and are stored again from other nodes",
        ),
        (e.lost, "cannot be read, and no node that answers has them"),
        (e.held, "are not used, and a retention hold keeps them"),
        (e.not_asked_for, "are not used, and go after a day"),
    ] {
        if count > 0 {
            let _ = writeln!(out, "  {count} {what}");
        }
    }
    if !e.problem.is_empty() {
        let _ = writeln!(out, "  it does not go on: {}", e.problem);
    }
    out
}

/// What the operator has to do with a device that is given up.
fn next(taken: &pb::RemoveDeviceResponse) -> String {
    if taken.path.is_empty() {
        return "the node's configuration does not name the device".to_owned();
    }
    let path = &taken.path;
    let config = format!("take {path} out of KISEKI_RAW_DEVICES before the node starts again");
    if taken.can_be_pulled {
        return format!("{config}; the disk can be pulled");
    }
    let beside = taken.beside.join(", ");
    if beside.is_empty() {
        return format!(
            "{config}; what else is on the disk is not known, so look before you pull it"
        );
    }
    format!("{config}; do NOT pull the disk, on which is also: {beside}")
}

/// Do it at the node, as the admin whose certificate this is.
pub fn run(step: &Step, node: &ServerTarget, json: bool) -> Result<String, String> {
    let (at, text, value) = match step {
        Step::List => {
            let (at, got) = on_one_node(node, |channel| async move {
                let ask = pb::ListDevicesRequest::default();
                Ok(Client::new(channel).list_devices(ask).await?.into_inner())
            })?;
            let all: Vec<_> = got.devices.iter().map(as_json).collect();
            (at, table(&got.devices), json!({ "devices": all }))
        }
        Step::Show(id) => {
            let (at, got) = on_one_node(node, |channel| async move {
                let device_id = id.clone();
                let ask = pb::GetDeviceRequest { device_id };
                Ok(Client::new(channel).get_device(ask).await?.into_inner())
            })?;
            let mut value = as_json(&got);
            value["records"] = json!(got.records);
            value["record_bytes"] = json!(got.record_bytes);
            (at, one(&got), value)
        }
        Step::Evacuate { id, megabytes } => {
            let (at, ()) = on_one_node(node, |channel| async move {
                let ask = pb::EvacuateDeviceRequest {
                    device_id: id.clone(),
                    throughput_mb_s: *megabytes,
                };
                Client::new(channel).evacuate_device(ask).await?;
                Ok(())
            })?;
            let text = format!(
                "what is on {id} moves to the other devices; `device show {id}` shows how far\n"
            );
            (at, text, json!({ "device_id": id, "evacuating": true }))
        }
        Step::Cancel(id) => {
            let (at, ()) = on_one_node(node, |channel| async move {
                let evacuation_id = id.clone();
                let ask = pb::CancelEvacuationRequest { evacuation_id };
                Client::new(channel).cancel_evacuation(ask).await?;
                Ok(())
            })?;
            let text = format!("{id} takes data again; what was moved stays where it is now\n");
            (at, text, json!({ "device_id": id, "evacuating": false }))
        }
        Step::Remove(id) => {
            let (at, taken) = on_one_node(node, |channel| async move {
                let device_id = id.clone();
                let ask = pb::RemoveDeviceRequest { device_id };
                Ok(Client::new(channel).remove_device(ask).await?.into_inner())
            })?;
            let next = next(&taken);
            let value = json!({
                "node_id": taken.node_id,
                "device_id": id,
                "path": taken.path,
                "resolved_path": taken.resolved_path,
                "serial": taken.serial,
                "beside": taken.beside,
                "can_be_pulled": taken.can_be_pulled,
                "next": next,
            });
            let text = format!(
                "nothing is on {id} any more ({}, serial {})\n{next}\n",
                taken.resolved_path, taken.serial
            );
            (at, text, value)
        }
    };
    Ok(at.said(&text, value, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked_at(at: &str, words: &[&str]) -> Result<Step, String> {
        let tls = ["--control", at, "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(step, _)| step)
    }

    #[test]
    fn the_words_say_what_to_do() {
        let asked = |words: &[&str]| asked_at("h:1", words);
        let id = || "d1".to_owned();
        assert_eq!(asked(&["list"]), Ok(Step::List));
        assert_eq!(asked(&["show", "d1"]), Ok(Step::Show(id())));
        assert_eq!(asked(&["cancel", "d1"]), Ok(Step::Cancel(id())));
        assert_eq!(asked(&["remove", "d1"]), Ok(Step::Remove(id())));
        let evacuate = |megabytes| {
            let id = id();
            Ok(Step::Evacuate { id, megabytes })
        };
        assert_eq!(asked(&["evacuate", "d1"]), evacuate(0));
        let slow = ["evacuate", "d1", "--throughput", "20"];
        assert_eq!(asked(&slow), evacuate(20));
        for wrong in [
            &[][..],
            &["list", "d1"],
            &["list", "--pool", "p"],
            &["show"],
            &["remove", "d1", "d2"],
            &["remove", "d1", "--throughput", "20"],
            &["evacuate"],
            &["evacuate", "d1", "--throughput", "fast"],
            &["evacuate", "d1", "--throughput", "-1"],
            &["evacuate", "d1", "--throughput", "1", "--throughput", "2"],
            &["add", "d1"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    /// A device of one node must not be looked for at another.
    #[test]
    fn one_node_has_to_be_named() {
        for words in [
            &["list"][..],
            &["show", "d1"],
            &["evacuate", "d1"],
            &["cancel", "d1"],
            &["remove", "d1"],
        ] {
            assert!(asked_at("h:1,", words).is_ok());
            let why = asked_at("h:1,h:2", words).unwrap_err();
            assert!(why.contains("about one node"), "{why}");
        }
    }

    /// ADR-050 D8: "pull it" is said of a whole disk with nothing else on it only.
    #[test]
    fn a_disk_with_something_else_on_it_is_not_to_be_pulled() {
        let mut taken = pb::RemoveDeviceResponse {
            path: "/dev/x".to_owned(),
            can_be_pulled: true,
            ..Default::default()
        };
        assert!(next(&taken).ends_with("the disk can be pulled"));
        taken.can_be_pulled = false;
        assert!(next(&taken).ends_with("look before you pull it"));
        taken.beside = vec!["the filesystem at /".to_owned()];
        assert!(
            next(&taken).ends_with("do NOT pull the disk, on which is also: the filesystem at /")
        );
        assert!(next(&taken).starts_with("take /dev/x out of KISEKI_RAW_DEVICES"));
        taken.path.clear();
        assert_eq!(
            next(&taken),
            "the node's configuration does not name the device"
        );
    }

    /// What an evacuation leaves behind is said, and why it stands still.
    #[test]
    fn what_stays_on_a_device_is_shown() {
        let device = pb::DeviceInfo {
            records: 3,
            evacuation: Some(pb::EvacuationProgress {
                lost: 2,
                problem: "no room".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let text = one(&device);
        assert!(text.contains("3 copies and fragments"), "{text}");
        assert!(text.contains("2 cannot be read, and no node"), "{text}");
        assert!(text.contains("does not go on: no room"), "{text}");
        assert!(!text.contains("retention hold"), "{text}");
        assert_eq!(as_json(&device)["evacuation"]["lost"], 2);
    }
}
