//! `kiseki-admin drain <node>` and `drain cancel <node>`: take a node out of the cluster, and keep
//! it after all (ADR-035). The leader of the control plane does both.

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;

use super::{on_control_leader, said, ServerTarget};

const TAKES: &str = "drain takes `<node-id>`, `cancel <node-id>`, `status` or `force …`";

/// What to do with a node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// Its shards and data move to others, and then it is out.
    Begin(u64),
    /// It stays. What has moved does not come back.
    Cancel(u64),
}

/// The words after `drain`, if it is one of these two.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let (words, _, flags) = said("drain", rest, &[])?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let id = |word: &str| {
        word.parse()
            .map_err(|_| format!("`{word}` is no node id; {TAKES}"))
    };
    let step = match words[..] {
        ["cancel", node] => Step::Cancel(id(node)?),
        [node] => Step::Begin(id(node)?),
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("drain")?))
}

/// Do it, as the cluster admin whose certificate this is.
pub fn run(step: Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    on_control_leader(control, |channel| async move {
        let mut there = Client::new(channel);
        match step {
            Step::Begin(node_id) => {
                let ask = pb::DrainNodeRequest { node_id };
                there.drain_node(ask).await.map(drop)
            }
            Step::Cancel(node_id) => {
                let ask = pb::CancelDrainRequest { node_id };
                there.cancel_drain(ask).await.map(drop)
            }
        }
    })?;
    Ok(match (step, json) {
        (Step::Begin(node), true) => format!("{{\"node_id\":{node},\"draining\":true}}\n"),
        (Step::Cancel(node), true) => format!("{{\"node_id\":{node},\"draining\":false}}\n"),
        (Step::Begin(node), false) => format!(
            "node {node} drains: its shards and data move to other nodes, and then it is out; \
             `drain status` shows it\n"
        ),
        (Step::Cancel(node), false) => {
            format!("node {node} stays; what has moved to other nodes does not come back\n")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_say_what_to_do() {
        let asked = |words: &[&str]| {
            let nodes = ["--control", "h:1,h:2", "--no-tls"];
            let all = words.iter().chain(&nodes).map(|w| (*w).to_owned());
            parse(&all.collect::<Vec<_>>()).map(|(step, _)| step)
        };
        assert_eq!(asked(&["3"]), Ok(Step::Begin(3)));
        assert_eq!(asked(&["cancel", "3"]), Ok(Step::Cancel(3)));
        for wrong in [
            &[][..],
            &["cancel"],
            &["node-3"],
            &["cancel", "all"],
            &["3", "4"],
            &["3", "--yes"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }
}
