//! `kiseki-admin tuning`: what one node is tuned to (ADR-025). A value that is set is that node's
//! alone, so the node has to be named.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;
use serde_json::Value;

use super::{on_one_node, said, ServerTarget};

const TAKES: &str = "tuning takes `show` or `set <name>=<number> …`; `show` lists the names";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Show,
    Set(Vec<(String, u32)>),
}

/// All parameters, by name.
fn fields(p: &mut pb::TuningParams) -> [(&'static str, &mut u32); 8] {
    [
        ("compaction_rate_mb_s", &mut p.compaction_rate_mb_s),
        ("gc_interval_s", &mut p.gc_interval_s),
        ("rebalance_rate_mb_s", &mut p.rebalance_rate_mb_s),
        ("scrub_interval_h", &mut p.scrub_interval_h),
        ("max_concurrent_repairs", &mut p.max_concurrent_repairs),
        ("stream_proc_poll_ms", &mut p.stream_proc_poll_ms),
        ("inline_threshold_bytes", &mut p.inline_threshold_bytes),
        ("raft_snapshot_interval", &mut p.raft_snapshot_interval),
    ]
}

/// The words after `tuning`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let (words, _, flags) = said("tuning", rest, &[])?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let step = match words[..] {
        ["show"] => Step::Show,
        ["set", ref all @ ..] if !all.is_empty() => {
            let mut set: Vec<(String, u32)> = Vec::new();
            for word in all {
                let (name, to) = word.split_once('=').ok_or(TAKES)?;
                let mut known = pb::TuningParams::default();
                if !fields(&mut known).iter().any(|(field, _)| *field == name) {
                    return Err(format!("there is no tuning parameter `{name}`; {TAKES}"));
                }
                if set.iter().any(|(before, _)| before == name) {
                    return Err(format!("{name} is there twice"));
                }
                let to = to.parse().map_err(|_| format!("{word}: not a number"))?;
                set.push((name.to_owned(), to));
            }
            Step::Set(set)
        }
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.one_node("tuning")?))
}

fn shown(mut params: pb::TuningParams) -> (String, Value) {
    let (mut text, mut value) = (String::new(), serde_json::Map::new());
    for (name, now) in fields(&mut params) {
        let _ = writeln!(text, "{name:<24} {now}");
        value.insert(name.to_owned(), (*now).into());
    }
    (text, value.into())
}

/// Show or set it at the node, as the admin whose certificate this is.
pub fn run(step: &Step, node: &ServerTarget, json: bool) -> Result<String, String> {
    let (at, params) = on_one_node(node, |channel| async move {
        let mut there = Client::new(channel);
        let ask = pb::GetTuningParamsRequest {};
        let mut params = there.get_tuning_params(ask).await?.into_inner();
        if let Step::Set(all) = step {
            // The call takes all of them.
            for (name, to) in all {
                let fields = fields(&mut params).into_iter();
                for (_, now) in fields.filter(|(field, _)| field == name) {
                    *now = *to;
                }
            }
            let params = Some(params);
            let ask = pb::SetTuningParamsRequest { params };
            there.set_tuning_params(ask).await?;
        }
        Ok(params)
    })?;
    let (mut text, value) = shown(params);
    if matches!(step, Step::Set(_)) {
        text.insert_str(0, "set at this node only; it goes by this now:\n");
    }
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
        assert_eq!(asked_at("h:1", &["show"]), Ok(Step::Show));
        let set = vec![
            ("rebalance_rate_mb_s".to_owned(), 80),
            ("gc_interval_s".to_owned(), 60),
        ];
        let words = ["set", "rebalance_rate_mb_s=80", "gc_interval_s=60"];
        assert_eq!(asked_at("h:1", &words), Ok(Step::Set(set)));
        for wrong in [
            &[][..],
            &["show", "gc_interval_s"],
            &["set"],
            &["set", "gc_interval_s"],
            &["set", "gc_interval_s=often"],
            &["set", "gc_interval_s=-1"],
            &["set", "speed=1"],
            &["set", "gc_interval_s=60", "gc_interval_s=70"],
            &["set", "gc_interval_s=60", "--all"],
        ] {
            assert!(asked_at("h:1", wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn one_node_has_to_be_named() {
        for words in [&["show"][..], &["set", "gc_interval_s=60"]] {
            let why = asked_at("h:1,h:2", words).unwrap_err();
            assert!(why.contains("about one node"), "{why}");
        }
    }

    #[test]
    fn every_value_is_shown() {
        let mut params = pb::TuningParams::default();
        for (field, at) in fields(&mut params).into_iter().zip(1..) {
            *field.1 = at;
        }
        let (text, value) = shown(params);
        assert_eq!(text.lines().count(), 8);
        assert_eq!(value["rebalance_rate_mb_s"], 3);
        assert!(text.contains("raft_snapshot_interval   8"), "{text}");
    }
}
