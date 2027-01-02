//! `kiseki-admin scrub`, `repair-chunk` and `repairs`: one node looks for lost copies, and tells
//! what it has repaired (ADR-025 W4). Each node does so for itself, so the node has to be named.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;
use serde_json::json;

use super::{on_one_node, said, ServerTarget, BOLD, RESET};

const TAKES: &str = "it is `scrub`, `repair-chunk <chunk-id>` with 64 hex digits, or \
                     `repairs [--limit N]` with N from 1 to 1000";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Begin to look at all that the node has.
    Scrub,
    Repair(String),
    /// The last ones.
    List(u32),
}

/// `command` is one of the three, and `rest` the words after it.
pub fn parse(command: &str, rest: &[String]) -> Result<(Step, ServerTarget), String> {
    const LIMIT: &str = "--limit";
    let (words, options, flags) = said(command, rest, &[LIMIT])?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let limit = options.get(LIMIT).map(|n| n.parse::<u32>().unwrap_or(0));
    let step = match (command, words[..].as_ref(), limit) {
        ("scrub", [], None) => Step::Scrub,
        ("repair-chunk", [id], None)
            if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Step::Repair((*id).into())
        }
        ("repairs", [], limit @ (None | Some(1..=1000))) => Step::List(limit.unwrap_or(100)),
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.one_node(command)?))
}

fn table(all: &[pb::RepairRecord]) -> String {
    if all.is_empty() {
        return "the node has repaired nothing since it started\n".into();
    }
    let mut out = format!(
        "{BOLD}{:<36} {:<17} {:<12} {}{RESET}\n",
        "REPAIR", "BEGUN BY", "STATE", "CHUNK"
    );
    for r in all {
        let _ = writeln!(
            out,
            "{:<36} {:<17} {:<12} {}\n  {}",
            r.repair_id, r.trigger, r.state, r.chunk_id_hex, r.detail
        );
    }
    out
}

/// Do it at the node, as the admin whose certificate this is.
pub fn run(step: &Step, node: &ServerTarget, json: bool) -> Result<String, String> {
    let (at, text, value) = match step {
        Step::Scrub => {
            let (at, got) = on_one_node(node, |channel| async move {
                let ask = pb::TriggerScrubRequest::default();
                Ok(Client::new(channel).trigger_scrub(ask).await?.into_inner())
            })?;
            let id = got.scrub_id;
            let text = format!("scrub {id} has begun; `repairs` shows what it found\n");
            (at, text, json!({ "scrub_id": id }))
        }
        Step::Repair(chunk) => {
            let (at, got) = on_one_node(node, |channel| async move {
                let chunk_id_hex = chunk.clone();
                let ask = pb::AdminRepairChunkRequest { chunk_id_hex };
                Ok(Client::new(channel).repair_chunk(ask).await?.into_inner())
            })?;
            let (id, whole) = (got.repair_id, got.already_healthy);
            let text = if whole {
                format!("nothing of chunk {chunk} was missing (repair {id})\n")
            } else {
                format!("chunk {chunk} is repaired (repair {id})\n")
            };
            (
                at,
                text,
                json!({ "repair_id": id, "already_healthy": whole }),
            )
        }
        Step::List(limit) => {
            let (at, got) = on_one_node(node, |channel| async move {
                let ask = pb::ListRepairsRequest { limit: *limit };
                Ok(Client::new(channel).list_repairs(ask).await?.into_inner())
            })?;
            let all = got.repairs.iter().map(|r| {
                json!({
                    "repair_id": r.repair_id,
                    "chunk_id": r.chunk_id_hex,
                    "trigger": r.trigger,
                    "state": r.state,
                    "started_at": r.started_at,
                    "finished_at": r.finished_at,
                    "detail": r.detail,
                })
            });
            let all: Vec<_> = all.collect();
            (at, table(&got.repairs), json!({ "repairs": all }))
        }
    };
    Ok(at.said(&text, value, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked_at(at: &str, command: &str, words: &[&str]) -> Result<Step, String> {
        let tls = ["--control", at, "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(command, &all).map(|(step, _)| step)
    }

    #[test]
    fn the_words_say_what_to_do() {
        let id = "ab".repeat(32);
        let asked = |command: &str, words: &[&str]| asked_at("h:1", command, words);
        assert_eq!(asked("scrub", &[]), Ok(Step::Scrub));
        assert_eq!(asked("repair-chunk", &[&id]), Ok(Step::Repair(id.clone())));
        assert_eq!(asked("repairs", &[]), Ok(Step::List(100)));
        assert_eq!(asked("repairs", &["--limit", "5"]), Ok(Step::List(5)));
        for (command, wrong) in [
            // The node looks at all pools, whatever the call names.
            ("scrub", &["--pool", "p"][..]),
            ("scrub", &["p"]),
            ("scrub", &["--limit", "5"]),
            ("repair-chunk", &[]),
            ("repair-chunk", &["ab"]),
            ("repair-chunk", &[&"zz".repeat(32)]),
            ("repairs", &["list"]),
            ("repairs", &["--limit", "0"]),
            ("repairs", &["--limit", "1001"]),
            ("repairs", &["--limit", "all"]),
        ] {
            assert!(asked(command, wrong).is_err(), "{command} {wrong:?}");
        }
        for (command, words) in [
            ("scrub", &[][..]),
            ("repair-chunk", &[&*id]),
            ("repairs", &[]),
        ] {
            let why = asked_at("h:1,h:2", command, words).unwrap_err();
            assert!(why.contains("about one node"), "{why}");
        }
    }

    #[test]
    fn a_repair_is_shown_with_what_came_of_it() {
        let repair = pb::RepairRecord {
            repair_id: "r1".into(),
            state: "failed".into(),
            detail: "no copy answers".into(),
            ..Default::default()
        };
        let text = table(&[repair]);
        assert!(text.contains("r1") && text.contains("failed"), "{text}");
        assert!(text.contains("no copy answers"), "{text}");
        assert!(table(&[]).contains("repaired nothing"));
    }
}
