//! `kiseki-admin shards by-itself|limits`: whether shards are split by themselves, and from when
//! on (`I-L6`, `I-L11`; ADR-033 §3b), for a cluster admin.

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;

use super::{on_control_leader, quota, ServerFlags, ServerTarget, RESET, YELLOW};

const TAKES: &str = "shards takes nothing, `by-itself show|on|off` or \
                     `limits objects=N bytes=<size> writes=<size> floor-from=N`";

/// Rows of a shard above which a split stops the reads of its namespace for longer than a client
/// is kept waiting (measured, ADR-033 §3b).
const LONG_PAUSE: u64 = 1_000_000;

/// What to do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Show,
    Set(pb::SetSplitsByItselfRequest),
}

/// The words after `shards`, of which there is one at least.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown shards option: {}", rest[i]));
        }
        i += 1;
    }
    let mut ask = pb::SetSplitsByItselfRequest::default();
    let step = match words[..] {
        ["by-itself", "show"] => Step::Show,
        ["by-itself", turn @ ("on" | "off")] => {
            ask.on = Some(turn == "on");
            Step::Set(ask)
        }
        ["limits", ref limits @ ..] if !limits.is_empty() => {
            for limit in limits {
                let (what, set) = limit.split_once('=').ok_or(TAKES)?;
                let number = || set.parse().map_err(|_| format!("{limit}: not a number"));
                let size = || quota::bytes(set).ok_or(format!("{limit}: not a size"));
                let field = match what {
                    "objects" => (&mut ask.objects, number()?),
                    "bytes" => (&mut ask.bytes, size()?),
                    "writes" => (&mut ask.writes, size()?),
                    "floor-from" => (&mut ask.floor_from, number()?),
                    _ => return Err(TAKES.into()),
                };
                if field.0.replace(field.1).is_some() {
                    return Err(format!("{what} is there twice"));
                }
            }
            Step::Set(ask)
        }
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("shards")?))
}

fn shown(got: pb::SplitsByItself, json: bool) -> String {
    let pb::SplitsByItself {
        on,
        objects,
        bytes,
        writes,
        floor_from,
    } = got;
    if json {
        return format!(
            r#"{{"on":{on},"objects":{objects},"bytes":{bytes},"writes":{writes},"floor_from":{floor_from}}}"#
        );
    }
    let on = if on { "on" } else { "off" };
    format!(
        "splits by themselves: {on}\n\
         a shard is split with {objects} objects, {bytes} bytes of small ones, or {writes} bytes a second\n\
         a bucket is split for the nodes from {floor_from} objects on\n"
    )
}

/// What is said when the limit is higher than a short pause allows.
fn warning(ask: &pb::SetSplitsByItselfRequest) -> String {
    match ask.objects {
        Some(objects) if objects > LONG_PAUSE => format!(
            "{YELLOW}a split of a shard with {objects} objects stops the reads of its bucket on each \
             node for about {} seconds; meanwhile they are told to try again{RESET}\n",
            // 5.6 s for a million.
            objects.saturating_mul(56) / (10 * LONG_PAUSE)
        ),
        _ => String::new(),
    }
}

/// Show or set it, as the cluster admin whose certificate this is.
pub fn run(step: Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Show => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::GetSplitsByItselfRequest {};
                let got = Client::new(channel).get_splits_by_itself(ask).await?;
                Ok(got.into_inner())
            })?;
            Ok(shown(got, json))
        }
        Step::Set(ask) => {
            on_control_leader(control, |channel| async move {
                Client::new(channel).set_splits_by_itself(ask).await?;
                Ok(())
            })?;
            Ok(if json {
                r#"{"set":true}"#.into()
            } else {
                format!("{}set; a split that has begun goes on\n", warning(&ask))
            })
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
        let none = pb::SetSplitsByItselfRequest::default();
        assert_eq!(asked(&["by-itself", "show"]), Ok(Step::Show));
        for (word, on) in [("on", true), ("off", false)] {
            let on = Some(on);
            let turned = pb::SetSplitsByItselfRequest { on, ..none };
            assert_eq!(asked(&["by-itself", word]), Ok(Step::Set(turned)));
        }
        let some = pb::SetSplitsByItselfRequest {
            objects: Some(20_000),
            writes: Some(4 << 20),
            ..none
        };
        let words = ["limits", "objects=20000", "writes=4MiB"];
        assert_eq!(asked(&words), Ok(Step::Set(some)));
        let others = pb::SetSplitsByItselfRequest {
            bytes: Some(1 << 30),
            floor_from: Some(5000),
            ..none
        };
        let words = ["limits", "bytes=1GiB", "floor-from=5000"];
        assert_eq!(asked(&words), Ok(Step::Set(others)));
        for wrong in [
            &["by-itself"][..],
            &["limits"],
            &["limits", "objects"],
            &["limits", "objects=many"],
            &["limits", "rows=1"],
            &["limits", "objects=1", "objects=2"],
            &["split"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn what_is_set_can_be_read_and_a_long_pause_is_told() {
        let got = pb::SplitsByItself {
            on: true,
            objects: 1,
            bytes: 2,
            writes: 3,
            floor_from: 4,
        };
        let json = r#"{"on":true,"objects":1,"bytes":2,"writes":3,"floor_from":4}"#;
        assert_eq!(shown(got, true), json);
        assert!(shown(got, false).starts_with("splits by themselves: on\na shard is split with 1"));
        let of = |objects| pb::SetSplitsByItselfRequest {
            objects: Some(objects),
            ..Default::default()
        };
        assert_eq!(warning(&of(1_000_000)), "");
        assert!(warning(&of(10_000_000)).contains("about 56 seconds"));
    }
}
