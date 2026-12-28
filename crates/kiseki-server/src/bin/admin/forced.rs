//! `kiseki-admin drain force`: force a dead node out although other voters are missing
//! (ADR-047 R3-13). Acknowledged writes can be lost, so it takes two cluster admins.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;

use super::{
    confirm_destructive, flag_value, json_escape, on_control_leader, ServerFlags, ServerTarget,
    RED, RESET,
};

/// What to do.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Ask for it.
    Propose {
        /// The dead node.
        node: u64,
        /// Why.
        reason: String,
    },
    /// Answer somebody else's request.
    Answer {
        /// The request.
        number: u64,
        /// Yes or no.
        approve: bool,
        /// Without a question.
        yes: bool,
    },
    /// Print the requests.
    Status,
}

const TAKES: &str = "drain force takes `<node-id> --reason TEXT`, `status`, \
                     `approve <request> [--yes]` or `refuse <request>`";

/// The words after `drain force`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let (mut words, mut reason, mut yes) = (Vec::new(), None, false);
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--reason" => reason = Some(flag_value(rest, &mut i)?),
            "--yes" => yes = true,
            _ if flags.take(rest, &mut i)? => {}
            word if word.starts_with("--") => {
                return Err(format!("unknown drain force option: {word}"))
            }
            word => words.push(word),
        }
        i += 1;
    }
    let number = |word: &str| word.parse::<u64>().map_err(|_| TAKES.to_owned());
    let step = match (words[..].as_ref(), reason) {
        (["status"], None) if !yes => Step::Status,
        (["approve", asked], None) => Step::Answer {
            number: number(asked)?,
            approve: true,
            yes,
        },
        (["refuse", asked], None) if !yes => Step::Answer {
            number: number(asked)?,
            approve: false,
            yes,
        },
        ([node], Some(reason)) if !yes => Step::Propose {
            node: number(node)?,
            reason,
        },
        _ => return Err(TAKES.to_owned()),
    };
    Ok((step, flags.target("drain force")?))
}

/// Do it.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Propose { node, reason } => {
            let made = on_control_leader(control, |channel| async move {
                let ask = pb::ProposeForcedRemovalRequest {
                    node_id: *node,
                    reason: reason.clone(),
                };
                let made = Client::new(channel).propose_forced_removal(ask).await?;
                Ok(made.into_inner())
            })?;
            Ok(if json {
                as_json(&made)
            } else {
                format!(
                    "{}Another cluster admin has to approve it within an hour:\n  \
                     kiseki-admin drain force approve {}\n",
                    shown(&made),
                    made.number
                )
            })
        }
        Step::Status => {
            let all = requests(control)?;
            Ok(if json {
                let all: Vec<_> = all.iter().map(as_json).collect();
                format!("[{}]", all.join(","))
            } else if all.is_empty() {
                "no request to force a node out\n".to_owned()
            } else {
                all.iter().map(shown).collect::<Vec<_>>().join("\n")
            })
        }
        Step::Answer {
            number,
            approve,
            yes,
        } => {
            if *approve && !yes {
                let all = requests(control)?;
                let asked = all.iter().find(|r| r.number == *number);
                let asked = asked.ok_or("there is no such request, or it is over")?;
                let warning = format!(
                    "{}{RED}IRREVERSIBLE:{RESET} what only these voters and node {} hold is \
                     given up.",
                    shown(asked),
                    asked.node_id
                );
                if !confirm_destructive(&warning, &number.to_string()) {
                    return Ok("cancelled\n".to_owned());
                }
            }
            on_control_leader(control, |channel| async move {
                let ask = pb::AnswerForcedRemovalRequest {
                    number: *number,
                    approve: *approve,
                };
                Client::new(channel).answer_forced_removal(ask).await
            })?;
            Ok(if json {
                format!(r#"{{"number":{number},"approved":{approve}}}"#)
            } else if *approve {
                format!(
                    "request {number} is approved. Each shard takes most of a minute; \
                     `drain status` shows when the node is out.\n"
                )
            } else {
                format!("request {number} is refused\n")
            })
        }
    }
}

fn requests(control: &ServerTarget) -> Result<Vec<pb::ForcedRemovalInfo>, String> {
    on_control_leader(control, |channel| async move {
        let mut client = Client::new(channel);
        let all = client.list_forced_removals(pb::ListForcedRemovalsRequest {});
        Ok(all.await?.into_inner().requests)
    })
}

fn listed(nodes: &[u64]) -> String {
    let nodes: Vec<_> = nodes.iter().map(u64::to_string).collect();
    nodes.join(", ")
}

/// A request, for whoever has to decide.
fn shown(asked: &pb::ForcedRemovalInfo) -> String {
    let mut out = format!(
        "request {}: force node {} out\n  reason:      {}\n  proposed by: {}\n",
        asked.number, asked.node_id, asked.reason, asked.proposed_by
    );
    if !asked.approved_by.is_empty() {
        let _ = writeln!(out, "  approved by: {}", asked.approved_by);
    }
    out.push_str(
        "Acknowledged writes can be lost: those that only the node and these voters have\n",
    );
    for shard in &asked.shards {
        let _ = write!(out, "  shard {}:", shard.shard_id);
        if !shard.unsure.is_empty() {
            let unsure = listed(&shard.unsure);
            let _ = write!(out, "  may have lost writes: {unsure}");
        }
        if !shard.silent.is_empty() {
            let _ = write!(out, "  do not answer: {}", listed(&shard.silent));
        }
        out.push('\n');
    }
    for shard in &asked.beyond_help {
        let _ = writeln!(
            out,
            "  shard {shard}:  cannot be helped now: nobody leads it, its leader does not \
             answer, or it has no majority without the node"
        );
    }
    out
}

fn as_json(asked: &pb::ForcedRemovalInfo) -> String {
    let shard = |shard: &pb::ShardLack| {
        format!(
            r#"{{"shard_id":"{}","unsure":[{}],"silent":[{}]}}"#,
            json_escape(&shard.shard_id),
            listed(&shard.unsure),
            listed(&shard.silent)
        )
    };
    let shards: Vec<_> = asked.shards.iter().map(shard).collect();
    let beyond = asked.beyond_help.iter();
    let beyond: Vec<_> = beyond.map(|s| format!(r#""{}""#, json_escape(s))).collect();
    format!(
        r#"{{"number":{},"node_id":{},"reason":"{}","proposed_by":"{}","proposed_ms":{},"approved_by":"{}","approved_ms":{},"until_ms":{},"shards":[{}],"beyond_help":[{}]}}"#,
        asked.number,
        asked.node_id,
        json_escape(&asked.reason),
        json_escape(&asked.proposed_by),
        asked.proposed_ms,
        json_escape(&asked.approved_by),
        asked.approved_ms,
        asked.until_ms,
        shards.join(","),
        beyond.join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(line: &str) -> Result<Step, String> {
        let tls = "--control h:1 --ca a --cert c --key k";
        let words = line.split(' ').chain(tls.split(' '));
        let words: Vec<String> = words.map(str::to_owned).collect();
        parse(&words).map(|(step, _)| step)
    }

    #[test]
    fn a_forced_removal_is_asked_for_and_answered() {
        let propose = Step::Propose {
            node: 3,
            reason: "burnt".into(),
        };
        assert_eq!(asked("3 --reason burnt"), Ok(propose));
        assert_eq!(asked("status"), Ok(Step::Status));
        let answer = |approve, yes| Step::Answer {
            number: 7,
            approve,
            yes,
        };
        assert_eq!(asked("approve 7"), Ok(answer(true, false)));
        assert_eq!(asked("approve 7 --yes"), Ok(answer(true, true)));
        assert_eq!(asked("refuse 7"), Ok(answer(false, false)));
        // One who proposes is not asked to skip the question that another one gets.
        for wrong in [
            "3",
            "3 --reason burnt --yes",
            "approve",
            "approve x",
            "7 8",
            "--no",
        ] {
            assert!(asked(wrong).is_err(), "{wrong}");
        }
    }

    /// Whoever decides sees what can be lost.
    #[test]
    fn a_request_names_every_voter_that_is_missing() {
        let asked = pb::ForcedRemovalInfo {
            number: 7,
            node_id: 3,
            reason: "burnt".into(),
            proposed_by: "CN=ada".into(),
            shards: vec![pb::ShardLack {
                shard_id: "s1".into(),
                unsure: vec![2, 4],
                silent: vec![5],
            }],
            beyond_help: vec!["s2".into()],
            ..Default::default()
        };
        let text = shown(&asked);
        for part in [
            "node 3",
            "CN=ada",
            "burnt",
            "shard s1:  may have lost writes: 2, 4  do not answer: 5",
            "shard s2:  cannot be helped",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("approved by"));
        let json = as_json(&asked);
        assert!(json.contains(r#""unsure":[2, 4],"silent":[5]"#), "{json}");
    }
}
