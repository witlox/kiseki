//! `kiseki-admin shards by-itself|limits|merges`: whether shards are split and merged by themselves,
//! and from when on (`I-L6`, `I-L11`, ADR-033 §3b; `I-L13`, ADR-034 §4a), for a cluster admin; and
//! `shards keep`: which are not merged, for the tenant's admin. `shards bounds`: with how many a
//! bucket begins that the admin of a tenant makes (`I-L10`, ADR-033 §1a).

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;

use super::{namespace_of, on_control_leader, quota, ServerFlags, ServerTarget, RESET, YELLOW};

const TAKES: &str = "shards takes nothing, `by-itself show|on|off`, \
                     `limits objects=N bytes=<size> writes=<size> floor-from=N`, \
                     `merges below=PCT after=HOURS`, `keep <bucket> show|on|PCT|off`, \
                     `bounds show` or `bounds <tenant> show|min=N max=N|off`";

/// Rows of a shard above which a split stops the reads of its namespace for longer than a client
/// is kept waiting (measured, ADR-033 §3b).
const LONG_PAUSE: u64 = 1_000_000;

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Show,
    Set(pb::SetSplitsByItselfRequest),
    Merges(pb::SetMergesByItselfRequest),
    /// What the tenant's admin has set for a bucket.
    Kept(String),
    /// Per cent: none for what the cluster has set, 0 for no merge at all.
    Keep(String, Option<u32>),
    /// Of a tenant, or of the one whose admin asks.
    Bounds(Option<pb::OrgId>),
    /// `None`: the admin of the tenant makes no buckets.
    SetBounds(pb::OrgId, Option<pb::ShardBounds>),
}

/// The words after `bounds`.
fn bounds(words: &[&str]) -> Result<Step, String> {
    let (tenant, what) = match words {
        ["show"] => return Ok(Step::Bounds(None)),
        [tenant, what @ ..] => (*tenant, what),
        [] => return Err(TAKES.into()),
    };
    if uuid::Uuid::parse_str(tenant).is_err() {
        return Err(format!("`{tenant}` is no tenant id; {TAKES}"));
    }
    let value = tenant.to_owned();
    let tenant = pb::OrgId { value };
    let bounds = match what {
        ["show"] => return Ok(Step::Bounds(Some(tenant))),
        ["off"] => None,
        [one, other] => {
            let of = |name: &str| {
                let mut words = [one, other].into_iter();
                let set = words.find_map(|word| word.strip_prefix(name))?;
                set.parse::<u32>().ok()
            };
            let (min, max) = of("min=").zip(of("max=")).ok_or(TAKES)?;
            Some(pb::ShardBounds { min, max })
        }
        _ => return Err(TAKES.into()),
    };
    Ok(Step::SetBounds(tenant, bounds))
}

/// The words after `merges`.
fn merges(words: &[&str]) -> Result<Step, String> {
    let mut ask = pb::SetMergesByItselfRequest::default();
    for word in words {
        let (what, set) = word.split_once('=').ok_or(TAKES)?;
        let set = set.parse().map_err(|_| format!("{word}: not a number"))?;
        let field = match what {
            "below" => &mut ask.below_pct,
            "after" => &mut ask.after_hours,
            _ => return Err(TAKES.into()),
        };
        if field.replace(set).is_some() {
            return Err(format!("{what} is there twice"));
        }
    }
    Ok(Step::Merges(ask))
}

fn keep(bucket: &str, what: &str) -> Result<Step, String> {
    let below_pct = match what {
        "show" => return Ok(Step::Kept(bucket.to_owned())),
        "on" => Some(0),
        "off" => None,
        // 0 per cent is likelier a mistake than a way to say `on`.
        pct => match pct.parse() {
            Ok(pct @ 1..=50) => Some(pct),
            _ => return Err(format!("`{pct}` is not 1 to 50 per cent; {TAKES}")),
        },
    };
    Ok(Step::Keep(bucket.to_owned(), below_pct))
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
        ["merges", ref words @ ..] if !words.is_empty() => merges(words)?,
        ["keep", bucket, what] => keep(bucket, what)?,
        ["bounds", ref words @ ..] => bounds(words)?,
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
        merges_below_pct: below,
        merges_after_hours: after,
    } = got;
    if json {
        return format!(
            r#"{{"on":{on},"objects":{objects},"bytes":{bytes},"writes":{writes},"floor_from":{floor_from},"merges_below_pct":{below},"merges_after_hours":{after}}}"#
        );
    }
    let on = if on { "on" } else { "off" };
    let merges = if below == 0 {
        "no shards are merged by themselves\n".to_owned()
    } else {
        format!(
            "two neighbours are merged if both together have been below {below} per cent of each \
             limit for {after} hours\n"
        )
    };
    format!(
        "splits and merges by themselves: {on}\n\
         a shard is split with {objects} objects, {bytes} bytes of small ones, or {writes} bytes a second\n\
         a bucket is split for the nodes from {floor_from} objects on\n\
         {merges}"
    )
}

fn kept(below_pct: Option<u32>, json: bool) -> String {
    if json {
        let below = below_pct.map_or_else(|| "null".to_owned(), |pct| pct.to_string());
        return format!(r#"{{"below_pct":{below}}}"#);
    }
    match below_pct {
        None => "keep off: its shards are merged as the cluster merges shards\n".into(),
        Some(0) => "keep on: its shards are never merged by themselves\n".into(),
        Some(pct) => format!(
            "keep {pct}: two of its shards are merged only if both together are below {pct} per \
             cent of each split limit\n"
        ),
    }
}

fn shown_bounds(bounds: Option<pb::ShardBounds>, json: bool) -> String {
    match (bounds, json) {
        (Some(pb::ShardBounds { min, max }), true) => format!(r#"{{"min":{min},"max":{max}}}"#),
        (None, true) => r#"{"min":null,"max":null}"#.into(),
        (Some(pb::ShardBounds { min, max }), false) => {
            format!("`bucket make` makes a bucket with {min} to {max} shards\n")
        }
        (None, false) => "the tenant has no bounds, so `bucket make` makes no bucket\n".into(),
    }
}

/// `text`, or that it is set.
fn is_set(text: String, json: bool) -> String {
    if json {
        r#"{"set":true}"#.into()
    } else {
        text
    }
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

/// Show or set it, as the admin whose certificate this is.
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
            let text = format!("{}set; a split that has begun goes on\n", warning(&ask));
            Ok(is_set(text, json))
        }
        Step::Merges(ask) => {
            on_control_leader(control, |channel| async move {
                Client::new(channel).set_merges_by_itself(ask).await?;
                Ok(())
            })?;
            Ok(is_set("set; a merge that has begun goes on\n".into(), json))
        }
        Step::Kept(bucket) => {
            let namespace_id = Some(namespace_of(&bucket));
            let ask = pb::GetKeptShardsRequest { namespace_id };
            let got = on_control_leader(control, |channel| {
                let ask = ask.clone();
                async move {
                    let mut control = ControlServiceClient::new(channel);
                    Ok(control.get_kept_shards(ask).await?.into_inner())
                }
            })?;
            Ok(kept(got.below_pct, json))
        }
        Step::Bounds(org_id) => {
            let got = on_control_leader(control, |channel| {
                let org_id = org_id.clone();
                async move {
                    let ask = pb::GetShardBoundsRequest { org_id };
                    let mut control = ControlServiceClient::new(channel);
                    Ok(control.get_shard_bounds(ask).await?.into_inner())
                }
            })?;
            Ok(shown_bounds(got.bounds, json))
        }
        Step::SetBounds(tenant, bounds) => {
            on_control_leader(control, |channel| {
                let org_id = Some(tenant.clone());
                async move {
                    let ask = pb::SetShardBoundsRequest { org_id, bounds };
                    ControlServiceClient::new(channel)
                        .set_shard_bounds(ask)
                        .await?;
                    Ok(())
                }
            })?;
            let text = "set; the buckets that were made stay as they are\n";
            Ok(is_set(text.into(), json))
        }
        Step::Keep(bucket, below_pct) => {
            let namespace_id = Some(namespace_of(&bucket));
            let ask = pb::KeepShardsRequest {
                namespace_id,
                below_pct,
            };
            on_control_leader(control, |channel| {
                let ask = ask.clone();
                async move {
                    ControlServiceClient::new(channel).keep_shards(ask).await?;
                    Ok(())
                }
            })?;
            Ok(is_set("set; a merge that has begun goes on\n".into(), json))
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
            &["merges"],
            &["merges", "below"],
            &["merges", "below=-1"],
            &["merges", "above=1"],
            &["merges", "after=1", "after=1"],
            &["keep"],
            &["keep", "b"],
            &["keep", "b", "0"],
            &["keep", "b", "51"],
            &["keep", "b", "1", "2"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    /// `I-L13`.
    #[test]
    fn the_words_about_merges() {
        let of = |below_pct, after_hours| {
            Ok(Step::Merges(pb::SetMergesByItselfRequest {
                below_pct,
                after_hours,
            }))
        };
        assert_eq!(asked(&["merges", "below=0"]), of(Some(0), None));
        assert_eq!(
            asked(&["merges", "after=2", "below=9"]),
            of(Some(9), Some(2))
        );
        let bucket = || "b".to_owned();
        assert_eq!(asked(&["keep", "b", "show"]), Ok(Step::Kept(bucket())));
        for (word, pct) in [
            ("on", Some(0)),
            ("off", None),
            ("1", Some(1)),
            ("50", Some(50)),
        ] {
            assert_eq!(asked(&["keep", "b", word]), Ok(Step::Keep(bucket(), pct)));
        }
        let said = [None, Some(0), Some(7)];
        let json = said.map(|pct| kept(pct, true));
        assert_eq!(
            json,
            [
                r#"{"below_pct":null}"#,
                r#"{"below_pct":0}"#,
                r#"{"below_pct":7}"#
            ]
        );
        let begins = said.map(|pct| kept(pct, false).split(':').next().unwrap().to_owned());
        assert_eq!(begins, ["keep off", "keep on", "keep 7"]);
    }

    /// `I-L10`.
    #[test]
    fn the_words_about_bounds() {
        const ID: &str = "00000000-0000-0000-0000-000000000007";
        let tenant = || pb::OrgId { value: ID.into() };
        assert_eq!(asked(&["bounds", "show"]), Ok(Step::Bounds(None)));
        let of = asked(&["bounds", ID, "show"]);
        assert_eq!(of, Ok(Step::Bounds(Some(tenant()))));
        let set = pb::ShardBounds { min: 2, max: 9 };
        for (words, bounds) in [
            (&["bounds", ID, "min=2", "max=9"][..], Some(set)),
            (&["bounds", ID, "max=9", "min=2"], Some(set)),
            (&["bounds", ID, "off"], None),
        ] {
            assert_eq!(asked(words), Ok(Step::SetBounds(tenant(), bounds)));
        }
        for wrong in [
            &["bounds"][..],
            &["bounds", "off"],
            &["bounds", ID],
            &["bounds", "acme", "show"],
            &["bounds", ID, "min=2"],
            &["bounds", ID, "min=2", "min=3"],
            &["bounds", ID, "min=2", "max=many"],
            &["bounds", ID, "min=2", "max=9", "keep"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
        let said = [Some(set), None].map(|bounds| shown_bounds(bounds, true));
        assert_eq!(said, [r#"{"min":2,"max":9}"#, r#"{"min":null,"max":null}"#]);
        let said = [Some(set), None].map(|bounds| shown_bounds(bounds, false));
        assert!(said[0].contains("2 to 9") && said[1].contains("no bounds"));
    }

    #[test]
    fn what_is_set_can_be_read_and_a_long_pause_is_told() {
        let got = pb::SplitsByItself {
            on: true,
            objects: 1,
            bytes: 2,
            writes: 3,
            floor_from: 4,
            merges_below_pct: 5,
            merges_after_hours: 6,
        };
        let json = r#"{"on":true,"objects":1,"bytes":2,"writes":3,"floor_from":4,"merges_below_pct":5,"merges_after_hours":6}"#;
        assert_eq!(shown(got, true), json);
        let text = shown(got, false);
        let begins = "splits and merges by themselves: on\na shard is split with 1";
        assert!(text.starts_with(begins), "{text}");
        assert!(text.contains("below 5 per cent of each limit for 6 hours"));
        let none = pb::SplitsByItself {
            merges_below_pct: 0,
            ..got
        };
        assert!(shown(none, false).contains("no shards are merged by themselves"));
        let of = |objects| pb::SetSplitsByItselfRequest {
            objects: Some(objects),
            ..Default::default()
        };
        assert_eq!(warning(&of(1_000_000)), "");
        assert!(warning(&of(10_000_000)).contains("about 56 seconds"));
    }
}
