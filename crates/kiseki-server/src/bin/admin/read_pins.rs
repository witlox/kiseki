//! `kiseki-admin read-pins`: how long a read pin of a bucket may last (`I-V4`, ADR-060
//! D2), for the tenant's admin.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;

use super::{namespace_of, on_control_leader, ServerFlags, ServerTarget};

/// What to do with a bucket.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Show(String),
    /// Milliseconds: none for the default, 0 for no pins at all.
    Longest(String, Option<u64>),
}

const TAKES: &str = "read-pins takes `show <bucket>` or `longest <bucket> <seconds>|none|default`";

/// The words after `read-pins`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown read-pins option: {}", rest[i]));
        }
        i += 1;
    }
    let step = match words[..] {
        ["show", bucket] => Step::Show(bucket.to_owned()),
        ["longest", bucket, longest] => {
            let longest_ms = match longest {
                "default" => None,
                "none" => Some(0),
                // 0 seconds is likelier a mistake than a way to say `none`.
                seconds => match seconds.parse::<u64>() {
                    Ok(s @ 1..=300) => Some(s * 1000),
                    _ => return Err(format!("`{seconds}` is not 1 to 300 seconds; {TAKES}")),
                },
            };
            Step::Longest(bucket.to_owned(), longest_ms)
        }
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("read-pins")?))
}

fn shown(longest_ms: Option<u64>, json: bool) -> String {
    if json {
        let longest = longest_ms.map_or_else(|| "null".to_owned(), |ms| ms.to_string());
        return format!(r#"{{"longest_ms":{longest}}}"#);
    }
    match longest_ms {
        None => "longest default, 300 seconds\n".into(),
        Some(0) => "longest none: nobody can make a pin\n".into(),
        Some(ms) => format!("longest {} seconds\n", ms / 1000),
    }
}

/// Show or set it, as the tenant's admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Show(bucket) => {
            let got = on_control_leader(control, |channel| async move {
                let namespace_id = Some(namespace_of(bucket));
                let ask = pb::GetLongestReadPinRequest { namespace_id };
                let got = Client::new(channel).get_longest_read_pin(ask).await?;
                Ok(got.into_inner())
            })?;
            Ok(shown(got.longest_ms, json))
        }
        Step::Longest(bucket, longest_ms) => {
            on_control_leader(control, |channel| async move {
                let ask = pb::SetLongestReadPinRequest {
                    namespace_id: Some(namespace_of(bucket)),
                    longest_ms: *longest_ms,
                };
                Client::new(channel).set_longest_read_pin(ask).await?;
                Ok(())
            })?;
            Ok(if json {
                r#"{"set":true}"#.into()
            } else {
                "set; it counts for pins that are made from now on\n".into()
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
        assert_eq!(asked(&["show", "b"]), Ok(Step::Show("b".into())));
        for (word, ms) in [
            ("default", None),
            ("none", Some(0)),
            ("1", Some(1000)),
            ("300", Some(300_000)),
        ] {
            let step = asked(&["longest", "b", word]);
            assert_eq!(step, Ok(Step::Longest("b".into(), ms)));
        }
        for wrong in [
            &["longest", "b", "0"][..],
            &["longest", "b", "301"],
            &["longest", "b", "5m"],
            &["longest", "b"],
            &["show"],
            &[],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn what_is_set_can_be_read() {
        assert_eq!(shown(None, true), r#"{"longest_ms":null}"#);
        assert_eq!(shown(Some(0), true), r#"{"longest_ms":0}"#);
        assert_eq!(shown(Some(5000), false), "longest 5 seconds\n");
        assert!(shown(Some(0), false).contains("nobody"));
        assert!(shown(None, false).contains("300 seconds"));
    }
}
