//! `kiseki-admin operation-records read`: what was done with the tenant's data, one line
//! for each request.

use std::fmt::Write as _;
use std::io::Write as _;

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::operation_records_part::{Gap, Node, Part, Unreadable};

use super::{on_control_leader, ServerTarget};

pub const DAY_MS: u64 = 86_400_000;

/// A thousand records are in one message, each with names of any length.
pub const MESSAGE: usize = 64 << 20;

/// `2026-12-28T17:00:00Z`, or a day alone for its beginning, in milliseconds since 1970.
pub fn time(text: &str) -> Result<u64, String> {
    let wrong = || format!("`{text}` is not a time such as 2026-12-28T17:00:00Z (UTC)");
    let numbers = |text: &str, sep, limits: [u64; 3]| {
        let parts: Vec<_> = text.split(sep).collect();
        let [a, b, c] = parts[..] else { return None };
        let number = |part: &str, limit| {
            let digits = part.bytes().all(|b| b.is_ascii_digit());
            let n: u64 = part.parse().ok().filter(|_| digits)?;
            (n <= limit).then_some(n)
        };
        let [la, lb, lc] = limits;
        Some((number(a, la)?, number(b, lb)?, number(c, lc)?))
    };
    let (date, clock) = match text.split_once('T') {
        Some((date, clock)) => (date, clock.strip_suffix('Z').ok_or_else(wrong)?),
        None => (text, "0:0:0"),
    };
    let (year, month, day) = numbers(date, '-', [9999, 12, 31]).ok_or_else(wrong)?;
    let (h, m, s) = numbers(clock, ':', [23, 59, 59]).ok_or_else(wrong)?;
    if year < 1970 || month == 0 || day == 0 {
        return Err(wrong());
    }
    // Years begin in March, so that the leap day is a year's last.
    let (y, from_march) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * from_march + 2) / 5 + day - 1;
    let ms = (days - 719_468) * DAY_MS + (h * 3600 + m * 60 + s) * 1000;
    // The 31st of a month that has 30 days is another day.
    if shown(ms).get(..10) != Some(&format!("{year:04}-{month:02}-{day:02}")) {
        return Err(wrong());
    }
    Ok(ms)
}

/// As [`time`] takes it, with milliseconds.
pub fn shown(ms: u64) -> String {
    let (days, of_day) = (ms / DAY_MS + 719_468, ms % DAY_MS);
    let (era, of_era) = (days / 146_097, days % 146_097);
    let y = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * y + y / 4 - y / 100);
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let (year, month) = if from_march < 10 {
        (era * 400 + y, from_march + 3)
    } else {
        (era * 400 + y + 1, from_march - 9)
    };
    let (s, ms) = (of_day / 1000, of_day % 1000);
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

/// A name comes from a certificate or a provider: nothing in it may look like another field
/// or line.
pub fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn lines_of_node(node: &Node, text: &mut String) {
    let to = match node.complete_to_ms {
        0 => "nothing yet".to_owned(),
        ms => format!("complete to {}", shown(ms)),
    };
    let _ = writeln!(text, "// node {}: {to}", node.node_id);
    if node.removed_before_ms > 0 {
        let to = shown(node.removed_before_ms);
        let _ = writeln!(
            text,
            "// node {}: what ended before {to} was removed: its time was over, or there was no room",
            node.node_id
        );
    }
    for Gap {
        from_ms,
        to_ms,
        records,
    } in &node.gaps
    {
        let what = match records {
            Some(n) => format!("{n} records are missing"),
            None => "the node crashed: an unknown number of records is missing".to_owned(),
        };
        let (from, to) = (shown(*from_ms), shown(*to_ms));
        let _ = writeln!(text, "// node {}: {from} to {to}: {what}", node.node_id);
    }
}

fn line_of(record: &pb::OperationRecord) -> String {
    let id = |id: Option<&str>| id.unwrap_or("-").to_owned();
    let who = match &record.identity {
        Some(who) => format!("{} of {}", quoted(&who.subject), quoted(&who.issuer)),
        None if record.identity_sealed => "sealed".to_owned(),
        None => "-".to_owned(),
    };
    let mut line = format!(
        "{} {} {} {} bucket={} object={} bytes={} by={} identity={who}",
        shown(record.at_ms),
        record.surface,
        record.operation,
        record.outcome,
        id(record.namespace_id.as_ref().map(|ns| ns.value.as_str())),
        id(record.object.as_ref().map(|o| o.value.as_str())),
        record.bytes,
        quoted(&record.principal),
    );
    if record.hints > 0 {
        let _ = write!(line, " hints={}", record.hints);
    }
    if record.refusals > 0 {
        let _ = write!(line, " refusals={}", record.refusals);
    }
    if !record.workflow_ref.is_empty() {
        let _ = write!(line, " workflow={}", quoted(&record.workflow_ref));
    }
    if let Some(token) = record.fencing_token {
        let _ = write!(line, " fencing={token}");
    }
    let _ = write!(line, " #{}", record.sequence);
    if let Some(begun) = record.begun {
        let _ = write!(line, " begun=#{begun}");
    }
    line.push('\n');
    line
}

fn json_of(node: u64, record: &pb::OperationRecord) -> String {
    let identity = record.identity.as_ref();
    let identity =
        identity.map(|who| serde_json::json!({"issuer": who.issuer, "subject": who.subject}));
    let line = serde_json::json!({
        "node": node,
        "sequence": record.sequence,
        "at": shown(record.at_ms),
        "surface": record.surface,
        "operation": record.operation,
        "outcome": record.outcome,
        "begun": record.begun,
        "principal": record.principal,
        "identity": identity,
        "identity_sealed": record.identity_sealed,
        "namespace": record.namespace_id.as_ref().map(|ns| &ns.value),
        "object": record.object.as_ref().map(|o| &o.value),
        "workflow": Some(&record.workflow_ref).filter(|w| !w.is_empty()),
        "bytes": record.bytes,
        "fencing_token": record.fencing_token,
        "hints": Some(record.hints).filter(|n| *n > 0),
        "refusals": Some(record.refusals).filter(|n| *n > 0),
    });
    format!("{line}\n")
}

/// The lines for `part`. `node` is the one that the last [`Part::Node`] named.
pub fn lines(part: Part, node: &mut u64, json: bool) -> String {
    let mut text = String::new();
    match part {
        Part::Node(of) => {
            *node = of.node_id;
            if json {
                let gap = |g: &Gap| {
                    let (from, to) = (shown(g.from_ms), shown(g.to_ms));
                    serde_json::json!({"from": from, "to": to, "records": g.records})
                };
                let gaps: Vec<_> = of.gaps.iter().map(gap).collect();
                let complete = shown(of.complete_to_ms);
                let removed = Some(of.removed_before_ms).filter(|ms| *ms > 0).map(shown);
                let line = serde_json::json!({
                    "node": node, "complete_to": complete, "gaps": gaps, "removed_before": removed,
                });
                let _ = writeln!(text, "{line}");
            } else {
                lines_of_node(&of, &mut text);
            }
        }
        Part::Records(some) => {
            for record in &some.records {
                text.push_str(&if json {
                    json_of(*node, record)
                } else {
                    line_of(record)
                });
            }
        }
        Part::Unreadable(Unreadable {
            first_ms,
            last_ms,
            records,
            why,
            segment,
            given_up,
        }) => {
            let (first, last) = (shown(first_ms), shown(last_ms));
            let _ = if json {
                let line = serde_json::json!({
                    "node": node, "unreadable": records, "first": first, "last": last, "why": why,
                    "segment": segment, "given_up": given_up,
                });
                writeln!(text, "{line}")
            } else {
                let why = quoted(&why);
                writeln!(
                    text,
                    "// node {node}: {first} to {last}: {records} records cannot be read now: {why}"
                )
            };
        }
        Part::Events(of) => {
            let removed = Some(of.removed_before_ms).filter(|ms| *ms > 0).map(shown);
            let line = serde_json::json!({
                "events_after": of.confirmed, "first": of.first, "removed_before": removed,
            });
            let _ = writeln!(text, "{line}");
        }
        Part::Told(some) => {
            for event in &some.events {
                let line = serde_json::json!({
                    "event": event.sequence, "at": shown(event.at_ms), "type": event.r#type,
                    "actor": event.actor, "text": event.text,
                });
                let _ = writeln!(text, "{line}");
            }
        }
        // Not a part of what was done.
        Part::Fetched(_) | Part::EventsFetched(_) | Part::More(_) => {}
    }
    text
}

/// Whether `part` says that not all is there of what was asked for, which is from `from_ms` up
/// to `to_ms`, or up to now if that is 0.
fn is_incomplete(part: &Part, from_ms: u64, to_ms: u64) -> bool {
    match part {
        Part::Node(of) => {
            !of.gaps.is_empty()
                || of.complete_to_ms < to_ms.max(1)
                || from_ms < of.removed_before_ms
        }
        Part::Records(_)
        | Part::Fetched(_)
        | Part::More(_)
        | Part::Events(_)
        | Part::Told(_)
        | Part::EventsFetched(_) => false,
        Part::Unreadable(_) => true,
    }
}

/// Print the records of requests that ended at `from_ms` or later and before `to_ms`, as they
/// come.
pub fn run(from_ms: u64, to_ms: u64, at: &ServerTarget, json: bool) -> Result<String, String> {
    let incomplete = on_control_leader(at, |channel| async move {
        let ask = pb::ReadOperationRecordsRequest { from_ms, to_ms };
        let mut client = Client::new(channel).max_decoding_message_size(MESSAGE);
        let answer = client.read_operation_records(ask).await?;
        let mut parts = answer.into_inner();
        let (mut node, mut incomplete) = (0, false);
        while let Some(part) = parts.message().await? {
            let Some(part) = part.part else { continue };
            incomplete |= is_incomplete(&part, from_ms, to_ms);
            let text = lines(part, &mut node, json);
            let written = std::io::stdout().write_all(text.as_bytes());
            written.map_err(|e| tonic::Status::aborted(format!("the output: {e}")))?;
        }
        Ok(incomplete)
    })?;
    if incomplete {
        return Err("this is not all: the lines above say what is missing".into());
    }
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_what_the_calendar_says() {
        for (text, ms) in [
            ("1970-01-01", 0),
            ("2000-02-29T00:00:00Z", 951_782_400_000),
            ("2000-03-01", 951_868_800_000),
            ("2026-12-28T17:40:20Z", 1_798_479_620_000),
            ("2100-03-01", 4_107_542_400_000),
        ] {
            assert_eq!(time(text), Ok(ms), "{text}");
            assert!(shown(ms + 7).starts_with(&text[..10]), "{text}");
        }
        assert_eq!(shown(1_798_479_620_007), "2026-12-28T17:40:20.007Z");
        for text in [
            "",
            "now",
            "2026-12",
            "1969-12-31",
            "2026-02-29",
            "2100-02-29",
            "2026-04-31",
            "2026-13-01",
            "2026-00-01",
            "2026-01-00",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00+01:00",
            "2026-+1-01",
        ] {
            assert!(time(text).is_err(), "{text}");
        }
    }

    /// Every day for five hundred years goes there and back.
    #[test]
    fn every_day_is_read_as_it_is_shown() {
        for day in 0..182_621 {
            let ms = day * DAY_MS;
            assert_eq!(time(&shown(ms)[..10]), Ok(ms));
        }
    }

    fn record() -> pb::OperationRecord {
        pb::OperationRecord {
            sequence: 7,
            at_ms: 1000,
            surface: "s3".into(),
            operation: "write".into(),
            outcome: "done".into(),
            principal: "key\n1".into(),
            bytes: 12,
            ..pb::OperationRecord::default()
        }
    }

    fn one(record: pb::OperationRecord, json: bool) -> String {
        let records = vec![record];
        let part = pb::operation_records_part::Records { records };
        lines(Part::Records(part), &mut 3, json)
    }

    /// I-WA8.
    #[test]
    fn a_count_of_hints_says_how_many() {
        let hints = pb::OperationRecord {
            surface: "advisory".into(),
            operation: "hint".into(),
            bytes: 0,
            hints: 41,
            ..record()
        };
        let json: serde_json::Value = serde_json::from_str(&one(hints.clone(), true)).unwrap();
        assert_eq!(json["hints"], 41);
        assert!(one(hints, false).contains(" bytes=0 by=\"key\\n1\" identity=- hints=41 #7"));
        let other: serde_json::Value = serde_json::from_str(&one(record(), true)).unwrap();
        assert!(other["hints"].is_null());
    }

    /// I-T2.
    #[test]
    fn a_count_of_refusals_says_how_many() {
        let refusals = pb::OperationRecord {
            outcome: "over-quota".into(),
            bytes: 0,
            refusals: 12,
            ..record()
        };
        let json: serde_json::Value = serde_json::from_str(&one(refusals.clone(), true)).unwrap();
        assert_eq!(json["refusals"], 12);
        assert!(one(refusals, false).contains(" over-quota bucket=- object=- bytes=0 "));
        let other: serde_json::Value = serde_json::from_str(&one(record(), true)).unwrap();
        assert!(other["refusals"].is_null());
    }

    #[test]
    fn a_record_is_one_line() {
        assert_eq!(
            one(record(), false),
            "1970-01-01T00:00:01.000Z s3 write done bucket=- object=- bytes=12 \
             by=\"key\\n1\" identity=- #7\n"
        );
        let full = pb::OperationRecord {
            identity: Some(pb::operation_record::Identity {
                issuer: "https://idp".into(),
                subject: "ann identity=bob".into(),
            }),
            namespace_id: Some(pb::NamespaceId { value: "n".into() }),
            object: Some(pb::CompositionId { value: "o".into() }),
            workflow_ref: "w".into(),
            fencing_token: Some(4),
            begun: Some(6),
            ..record()
        };
        assert_eq!(
            one(full.clone(), false),
            "1970-01-01T00:00:01.000Z s3 write done bucket=n object=o bytes=12 by=\"key\\n1\" \
             identity=\"ann identity=bob\" of \"https://idp\" workflow=\"w\" fencing=4 #7 begun=#6\n"
        );
        let json: serde_json::Value = serde_json::from_str(&one(full, true)).unwrap();
        assert_eq!(json["node"], 3);
        assert_eq!(json["identity"]["subject"], "ann identity=bob");
        assert_eq!(json["begun"], 6);
        let sealed = pb::OperationRecord {
            identity_sealed: true,
            ..record()
        };
        assert!(one(sealed, false).contains("identity=sealed"));
    }

    /// Whoever reads the list is told where it has holes.
    #[test]
    fn what_is_missing_is_a_line_of_its_own() {
        let gap = |records| Gap {
            from_ms: 1000,
            to_ms: 2000,
            records,
        };
        let of = Node {
            node_id: 4,
            complete_to_ms: 5000,
            gaps: vec![gap(Some(9)), gap(None)],
            removed_before_ms: 0,
            confirmed_ms: None,
        };
        assert!(is_incomplete(&Part::Node(of.clone()), 0, 0));
        let whole = |complete_to_ms| {
            Part::Node(Node {
                gaps: Vec::new(),
                complete_to_ms,
                ..of.clone()
            })
        };
        assert!(!is_incomplete(&whole(5000), 0, 0) && !is_incomplete(&whole(5000), 0, 5000));
        assert!(is_incomplete(&whole(5000), 0, 5001) && is_incomplete(&whole(0), 0, 0));
        let mut node = 0;
        let text = lines(Part::Node(of.clone()), &mut node, false);
        assert_eq!(node, 4);
        let text: Vec<_> = text.lines().collect();
        assert_eq!(text[0], "// node 4: complete to 1970-01-01T00:00:05.000Z");
        assert!(text[1].ends_with("02.000Z: 9 records are missing"));
        assert!(text[2].contains("crashed"));
        let json = lines(Part::Node(of), &mut node, true);
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["gaps"][0]["records"], 9);
        assert!(json["gaps"][1]["records"].is_null());
        let part = Unreadable {
            first_ms: 1000,
            last_ms: 2000,
            records: 5,
            why: "gone".into(),
            segment: String::new(),
            given_up: false,
        };
        assert!(is_incomplete(&Part::Unreadable(part.clone()), 0, 0));
        let text = lines(Part::Unreadable(part), &mut node, false);
        assert!(text.contains("node 4") && text.contains("5 records cannot be read now"));
    }

    /// Whoever asks for a time that is over is not told that nothing happened then.
    #[test]
    fn what_was_removed_is_a_line_of_its_own() {
        let of = Node {
            node_id: 4,
            complete_to_ms: 5000,
            gaps: Vec::new(),
            removed_before_ms: 3000,
            confirmed_ms: None,
        };
        assert!(is_incomplete(&Part::Node(of.clone()), 2999, 0));
        assert!(!is_incomplete(&Part::Node(of.clone()), 3000, 0));
        let text = lines(Part::Node(of.clone()), &mut 0, false);
        assert!(text.contains("before 1970-01-01T00:00:03.000Z was removed"));
        let json = lines(Part::Node(of), &mut 0, true);
        assert!(json.contains(r#""removed_before":"1970-01-01T00:00:03.000Z""#));
    }
}
