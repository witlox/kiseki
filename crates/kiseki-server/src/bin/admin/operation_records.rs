//! `kiseki-admin operation-records`: which records are kept of what is done with the
//! tenant's data (`I-NG7`), for its admin.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::set_operation_records_request::{ReadsIn, What};

use super::records_kept::{self, Kept};
use super::records_pipeline::{self, Pipeline};
use super::{namespace_of, on_control_leader, records_read, ServerFlags, ServerTarget};

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Print what holds.
    Show,
    /// Turn a switch.
    Turn(What),
    /// Print the records from the first time to before the second one.
    Read(u64, u64),
    /// How long they are kept.
    Kept(Kept),
    /// Whether they wait for a receiver.
    Pipeline(Pipeline),
}

const TAKES: &str = "operation-records takes `show`, `reads on|off [<bucket>]`, `first on|off`, \
                     `read <from> [<to>]`, `hold show|on|off [<tenant>]`, `limits show`, \
                     `limits [node <id>] [<n> days] [<n> percent]`, `limits events <n> days`, `pipeline show|on|off|waiting`, `pipeline off <tenant>`, \
                     `pipeline give-up <node> <segment>` or `receive <directory> [once]`";

/// The words after `operation-records`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown operation-records option: {}", rest[i]));
        }
        i += 1;
    }
    let on = |word: &str| match word {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("`{other}` is neither on nor off; {TAKES}")),
    };
    let step = match words[..] {
        ["show"] => Step::Show,
        ["read", from] => Step::Read(records_read::time(from)?, 0),
        ["read", from, to] => {
            let (from, to) = (records_read::time(from)?, records_read::time(to)?);
            if to <= from {
                return Err("the records end before they begin".into());
            }
            Step::Read(from, to)
        }
        ["first", word] => Step::Turn(What::First(on(word)?)),
        ["reads", word] => Step::Turn(What::Reads(on(word)?)),
        ["reads", word, bucket] => Step::Turn(What::ReadsIn(ReadsIn {
            namespace_id: Some(namespace_of(bucket)),
            on: on(word)?,
        })),
        ["pipeline" | "receive", ..] => {
            Step::Pipeline(records_pipeline::parse(&words).ok_or(TAKES)?)
        }
        ["hold" | "limits", ..] => Step::Kept(records_kept::parse(&words).ok_or(TAKES)?),
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("operation-records")?))
}

fn shown(got: &pb::GetOperationRecordsResponse, json: bool) -> String {
    let (first, reads, hipaa) = (got.first, got.reads, got.hipaa);
    let namespaces = got.reads_in.iter().map(|ns| ns.value.as_str());
    if json {
        let namespaces: Vec<_> = namespaces.map(|ns| format!(r#""{ns}""#)).collect();
        let namespaces = namespaces.join(",");
        return format!(
            r#"{{"first":{first},"reads":{reads},"hipaa":{hipaa},"reads_in":[{namespaces}]}}"#
        );
    }
    let on = |on: bool| if on { "on" } else { "off" };
    let mut text = format!("first {}\nreads {}\n", on(first), on(reads));
    for ns in namespaces {
        let _ = writeln!(text, "reads on {ns}");
    }
    if hipaa || first {
        let why = if hipaa {
            "the tenant has a HIPAA tag"
        } else {
            "nothing is done without a record"
        };
        let _ = writeln!(text, "// all reads are recorded: {why}");
    }
    text
}

/// Show or turn the switches of the tenant whose admin's certificate this is.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Read(from, to) => records_read::run(*from, *to, control, json),
        Step::Kept(what) => records_kept::run(what, control, json),
        Step::Pipeline(what) => records_pipeline::run(what, control, json),
        Step::Show => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::GetOperationRecordsRequest {};
                let got = Client::new(channel).get_operation_records(ask).await?;
                Ok(got.into_inner())
            })?;
            Ok(shown(&got, json))
        }
        Step::Turn(what) => {
            on_control_leader(control, |channel| async move {
                let what = Some(what.clone());
                let ask = pb::SetOperationRecordsRequest { what };
                Client::new(channel).set_operation_records(ask).await?;
                Ok(())
            })?;
            Ok(if json {
                r#"{"set":true}"#.into()
            } else {
                "set; every node goes by it within seconds\n".into()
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
    fn a_switch_is_named_with_what_it_is_set_to() {
        let reads_in = |on| ReadsIn {
            namespace_id: Some(namespace_of("b")),
            on,
        };
        for (words, step) in [
            (&["show"][..], Step::Show),
            (&["read", "1970-01-02"], Step::Read(86_400_000, 0)),
            (
                &["read", "1970-01-02", "1970-01-03"],
                Step::Read(86_400_000, 172_800_000),
            ),
            (&["first", "on"], Step::Turn(What::First(true))),
            (&["first", "off"], Step::Turn(What::First(false))),
            (&["reads", "on"], Step::Turn(What::Reads(true))),
            (&["reads", "off"], Step::Turn(What::Reads(false))),
            (
                &["reads", "on", "b"],
                Step::Turn(What::ReadsIn(reads_in(true))),
            ),
            (
                &["reads", "off", "b"],
                Step::Turn(What::ReadsIn(reads_in(false))),
            ),
        ] {
            assert_eq!(asked(words), Ok(step));
        }
        for words in [
            &[][..],
            &["show", "b"],
            &["read"],
            &["read", "yesterday"],
            &["read", "1970-01-03", "1970-01-02"],
            &["read", "1970-01-02", "1970-01-02"],
            &["first"],
            &["first", "on", "b"],
            &["reads"],
            &["reads", "b"],
            &["reads", "b", "on"],
            &["reads", "on", "b", "c"],
            &["show", "--force"],
        ] {
            assert!(asked(words).is_err(), "{words:?}");
        }
    }

    /// Whoever sees "reads off" beside a HIPAA tag is told that they are recorded.
    #[test]
    fn what_holds_is_shown_in_the_words_that_set_it() {
        let ns = pb::NamespaceId { value: "7".into() };
        let got = |first, reads, hipaa, reads_in: &[pb::NamespaceId]| {
            let reads_in = reads_in.to_vec();
            pb::GetOperationRecordsResponse {
                first,
                reads,
                reads_in,
                hipaa,
            }
        };
        let text = |got| shown(&got, false);
        assert_eq!(text(got(false, true, false, &[])), "first off\nreads on\n");
        let some = text(got(false, false, false, std::slice::from_ref(&ns)));
        assert_eq!(some, "first off\nreads off\nreads on 7\n");
        assert!(text(got(false, false, true, &[])).contains("HIPAA"));
        assert!(text(got(true, false, false, &[])).contains("all reads are recorded"));
        assert_eq!(
            shown(&got(true, false, true, &[ns]), true),
            r#"{"first":true,"reads":false,"hipaa":true,"reads_in":["7"]}"#
        );
    }
}
