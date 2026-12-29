//! `kiseki-admin operation-records limits` and `… hold`: when records leave the audit log.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;

use super::records_read::{shown, DAY_MS};
use super::{on_control_leader, ServerTarget};

/// Millionths in a hundredth.
const PERCENT: u64 = 10_000;

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Kept {
    /// Print the limits.
    Limits,
    /// Set them.
    SetLimits(pb::RecordLimits),
    /// Print who holds the records: of this tenant, or of the own one.
    Hold(Option<pb::OrgId>),
    /// Set a hold or lift it.
    SetHold(Option<pb::OrgId>, bool),
}

/// `0.5` and the like, in millionths. No more than four digits after the point.
fn percent(text: &str) -> Option<u64> {
    let (whole, part) = text.split_once('.').unwrap_or((text, "0"));
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(part) || part.len() > 4 {
        return None;
    }
    let part: u64 = format!("{part:0<4}").parse().ok()?;
    let whole: u64 = whole.parse().ok()?;
    whole.checked_mul(PERCENT)?.checked_add(part)
}

/// The words from `limits` or `hold` on.
pub fn parse(words: &[&str]) -> Option<Kept> {
    let tenant = |id: &str| {
        let value = uuid::Uuid::parse_str(id).ok()?.to_string();
        Some(Some(pb::OrgId { value }))
    };
    let on = |word: &str| match word {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    match words {
        ["limits", "show"] => Some(Kept::Limits),
        ["limits", "events", days, "days"] => {
            let days: u64 = days.parse().ok()?;
            Some(Kept::SetLimits(pb::RecordLimits {
                events_kept_ms: Some(days.checked_mul(DAY_MS)?),
                ..Default::default()
            }))
        }
        ["limits", rest @ ..] => {
            let mut to = pb::RecordLimits::default();
            let pairs = rest.chunks_exact(2);
            if !pairs.remainder().is_empty() {
                return None;
            }
            for pair in pairs {
                // Each once.
                let (place, value) = match pair {
                    ["node", id] => (&mut to.node_id, id.parse().ok()?),
                    [days, "days"] => {
                        let days: u64 = days.parse().ok()?;
                        (&mut to.kept_ms, days.checked_mul(DAY_MS)?)
                    }
                    [share, "percent"] => (&mut to.share_ppm, percent(share)?),
                    _ => return None,
                };
                if place.replace(value).is_some() {
                    return None;
                }
            }
            (to.kept_ms.is_some() || to.share_ppm.is_some()).then_some(Kept::SetLimits(to))
        }
        ["hold", "show"] => Some(Kept::Hold(None)),
        ["hold", "show", id] => Some(Kept::Hold(tenant(id)?)),
        ["hold", word] => Some(Kept::SetHold(None, on(word)?)),
        ["hold", word, id] => Some(Kept::SetHold(tenant(id)?, on(word)?)),
        _ => None,
    }
}

fn limits_shown(limits: &[pb::RecordLimits], json: bool) -> String {
    let mut text = String::new();
    for of in limits {
        let (ms, ppm) = (of.kept_ms.unwrap_or(0), of.share_ppm.unwrap_or(0));
        if json {
            let mut line = serde_json::json!({"node": of.node_id, "kept_ms": ms, "share_ppm": ppm});
            if let Some(events) = of.events_kept_ms {
                line["events_kept_ms"] = events.into();
            }
            let _ = writeln!(text, "{line}");
            continue;
        }
        let whose = of.node_id.map(|id| format!("node {id}"));
        let whose = whose.unwrap_or_else(|| "cluster".to_owned());
        let share = format!("{}.{:04}", ppm / PERCENT, ppm % PERCENT);
        let share = share.trim_end_matches('0').trim_end_matches('.');
        let _ = writeln!(text, "{whose}: {} days {share} percent", ms / DAY_MS);
        if let Some(events) = of.events_kept_ms {
            let _ = writeln!(text, "{whose}, events: {} days", events / DAY_MS);
        }
    }
    text
}

fn hold_shown(held: &pb::RecordHold, json: bool) -> String {
    let at = |ms: Option<u64>| ms.map(shown);
    let (tenant, cluster) = (at(held.by_tenant_ms), at(held.by_cluster_ms));
    let from = at(Some(held.from_ms).filter(|ms| *ms > 0));
    if json {
        let line = serde_json::json!({
            "by_tenant_since": tenant, "by_cluster_since": cluster, "removed_before": from,
        });
        return format!("{line}\n");
    }
    let mut text = String::new();
    for (whose, since) in [("the tenant", tenant), ("the cluster", cluster)] {
        let since = since.map_or_else(|| "no".to_owned(), |since| format!("since {since}"));
        let _ = writeln!(text, "held by {whose}: {since}");
    }
    if let Some(from) = from {
        let _ = writeln!(text, "// what ended before {from} had been removed already");
    }
    text
}

/// Do it.
pub fn run(what: &Kept, control: &ServerTarget, json: bool) -> Result<String, String> {
    match what.clone() {
        Kept::Limits => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::GetRecordLimitsRequest {};
                let got = Client::new(channel).get_record_limits(ask).await?;
                Ok(got.into_inner())
            })?;
            Ok(limits_shown(&got.limits, json))
        }
        Kept::SetLimits(limits) => {
            on_control_leader(control, |channel| async move {
                let limits = Some(limits);
                let ask = pb::SetRecordLimitsRequest { limits };
                Client::new(channel).set_record_limits(ask).await?;
                Ok(())
            })?;
            Ok(if json {
                "{\"set\":true}\n".into()
            } else {
                "set; a lower limit counts for records that are made from now on\n".into()
            })
        }
        Kept::Hold(tenant_id) => {
            let got = on_control_leader(control, |channel| {
                let tenant_id = tenant_id.clone();
                async move {
                    let ask = pb::GetRecordHoldRequest { tenant_id };
                    let got = Client::new(channel).get_record_hold(ask).await?;
                    Ok(got.into_inner())
                }
            })?;
            Ok(hold_shown(&got, json))
        }
        Kept::SetHold(tenant_id, on) => {
            let got = on_control_leader(control, |channel| {
                let tenant_id = tenant_id.clone();
                async move {
                    let ask = pb::SetRecordHoldRequest { tenant_id, on };
                    let got = Client::new(channel).set_record_hold(ask).await?;
                    Ok(got.into_inner())
                }
            })?;
            Ok(hold_shown(&got, json))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "00000000-0000-0000-0000-000000000007";

    #[test]
    fn the_words_say_what_is_meant() {
        let limits = |node_id, days: Option<u64>, share_ppm| {
            Some(Kept::SetLimits(pb::RecordLimits {
                node_id,
                kept_ms: days.map(|d| d * DAY_MS),
                share_ppm,
                events_kept_ms: None,
            }))
        };
        let events = pb::RecordLimits {
            events_kept_ms: Some(400 * DAY_MS),
            ..Default::default()
        };
        let tenant = || Some(pb::OrgId { value: ID.into() });
        for (words, meant) in [
            (&["limits", "show"][..], Some(Kept::Limits)),
            (&["limits", "30", "days"], limits(None, Some(30), None)),
            (
                &["limits", "node", "3", "0.5", "percent", "90", "days"],
                limits(Some(3), Some(90), Some(5000)),
            ),
            (&["hold", "show"], Some(Kept::Hold(None))),
            (&["hold", "show", ID], Some(Kept::Hold(tenant()))),
            (&["hold", "on"], Some(Kept::SetHold(None, true))),
            (&["hold", "off", ID], Some(Kept::SetHold(tenant(), false))),
            (
                &["limits", "events", "400", "days"],
                Some(Kept::SetLimits(events)),
            ),
            (&["limits", "events", "400"], None),
            (&["limits", "events", "400", "days", "node", "3"], None),
            (&["limits"], None),
            (&["limits", "node", "3"], None),
            (&["limits", "30"], None),
            (&["limits", "30", "days", "40", "days"], None),
            (&["limits", "-1", "days"], None),
            (&["limits", "30", "hours"], None),
            (&["hold"], None),
            (&["hold", "maybe"], None),
            (&["hold", "on", "acme"], None),
        ] {
            assert_eq!(parse(words), meant, "{words:?}");
        }
    }

    #[test]
    fn a_share_is_read_as_it_is_shown() {
        for (text, ppm) in [
            ("1", 10_000),
            ("0.1", 1000),
            ("10", 100_000),
            ("2.0375", 20_375),
        ] {
            assert_eq!(percent(text), Some(ppm));
            let of = pb::RecordLimits {
                node_id: Some(3),
                kept_ms: Some(DAY_MS),
                share_ppm: Some(ppm),
                events_kept_ms: None,
            };
            let line = format!("node 3: 1 days {text} percent\n");
            assert_eq!(limits_shown(&[of], false), line);
            let cluster = pb::RecordLimits {
                node_id: None,
                events_kept_ms: Some(400 * DAY_MS),
                ..of
            };
            assert_eq!(
                limits_shown(&[cluster], false),
                format!("cluster: 1 days {text} percent\ncluster, events: 400 days\n")
            );
            let json: serde_json::Value =
                serde_json::from_str(&limits_shown(&[cluster], true)).unwrap();
            assert_eq!(json["events_kept_ms"], 400 * DAY_MS);
        }
        for wrong in ["", ".5", "1.", "0.00001", "1%", "-1", "1e3"] {
            assert_eq!(percent(wrong), None, "{wrong}");
        }
    }

    /// Whoever sets a hold is told from when on it helps.
    #[test]
    fn a_hold_says_what_it_came_too_late_for() {
        let held = pb::RecordHold {
            by_tenant_ms: Some(DAY_MS),
            by_cluster_ms: None,
            from_ms: 1000,
        };
        let text = hold_shown(&held, false);
        let text: Vec<_> = text.lines().collect();
        assert_eq!(
            text[0],
            "held by the tenant: since 1970-01-02T00:00:00.000Z"
        );
        assert_eq!(text[1], "held by the cluster: no");
        assert!(text[2].contains("before 1970-01-01T00:00:01.000Z had been removed"));
        let json: serde_json::Value = serde_json::from_str(&hold_shown(&held, true)).unwrap();
        assert!(json["by_cluster_since"].is_null());
        assert_eq!(json["removed_before"], "1970-01-01T00:00:01.000Z");
    }
}
