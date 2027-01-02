//! `kiseki-admin shards by-itself|limits|merges`: whether shards are split and merged by themselves,
//! and from when on (`I-L6`, `I-L11`, ADR-033 §3b; `I-L13`, ADR-034 §4a), for a cluster admin; and
//! `shards keep`: which are not merged, for the tenant's admin. `shards bounds`: with how many a
//! bucket begins that the admin of a tenant makes (`I-L10`, ADR-033 §1a).
//! `kiseki-admin shard`: one of them, for a cluster admin.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;

use serde_json::{json, Value};

use super::{
    namespace_of, on_control_leader, on_leader, on_one_node, quota, said, Asked, ServerFlags,
    ServerTarget, A_NODE, BOLD, RESET, YELLOW,
};

const TAKES: &str = "shards takes nothing, `by-itself show|on|off`, \
                     `limits objects=N bytes=<size> writes=<size> floor-from=N`, \
                     `merges below=PCT after=HOURS`, `keep <bucket> show|on|PCT|off`, \
                     `bounds show` or `bounds <tenant> show|min=N max=N|off`";

const ONE_TAKES: &str = "shard takes `list [--tenant ID]`, `show <id>`, `split <id>` or \
                         `merge <id> <id>`";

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
    /// What one node holds, of a tenant if one is named.
    Held(Option<String>),
    /// One of them.
    HeldOne(String),
    /// In the middle of its range.
    Split(String),
    /// Two neighbours, in any order.
    Merge(String, String),
}

/// The words after `shard`.
pub fn parse_one(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    const TENANT: &str = "--tenant";
    let (words, mut options, flags) = said("shard", rest, &[TENANT])?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let is_id = |id: &&str| uuid::Uuid::parse_str(id).is_ok();
    let no_id = words.iter().skip(1).find(|id| !is_id(id));
    if let Some(no_id) = no_id {
        return Err(format!("`{no_id}` is no shard id; {ONE_TAKES}"));
    }
    let tenant = options.remove(TENANT);
    let step = match (words[..].as_ref(), tenant) {
        (["list"], tenant) => Step::Held(tenant),
        (["show", id], None) => Step::HeldOne((*id).into()),
        (["split", id], None) => Step::Split((*id).into()),
        (["merge", one, other], None) => Step::Merge((*one).into(), (*other).into()),
        _ => return Err(ONE_TAKES.into()),
    };
    let target = match step {
        Step::Held(_) | Step::HeldOne(_) => flags.one_node("shard")?,
        _ => flags.target("shard")?,
    };
    Ok((step, target))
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
    let mut flags = ServerFlags::control();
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn held_as_json(shard: &pb::AdminShardInfo) -> Value {
    json!({
        "shard_id": shard.shard_id,
        "tenant_id": shard.tenant_id,
        "leader": shard.leader_node,
        "members": shard.members,
        "last_applied_log_index": shard.last_applied_log_index,
        "maintenance": shard.maintenance,
        "entry_count": shard.entry_count,
        "range_start": hex(&shard.range_start),
        "range_end": hex(&shard.range_end),
    })
}

fn held(all: &[pb::AdminShardInfo]) -> String {
    if all.is_empty() {
        return "the node holds no such shard\n".into();
    }
    let mut out = format!(
        "{BOLD}{:<36} {:<36} {:<8} {}{RESET}\n",
        "SHARD", "TENANT", "LEADER", "VOTERS"
    );
    for shard in all {
        let _ = writeln!(
            out,
            "{:<36} {:<36} {:<8} {}{}",
            shard.shard_id,
            shard.tenant_id,
            shard.leader_node,
            shard.members.join(" "),
            if shard.maintenance {
                "  in maintenance"
            } else {
                ""
            },
        );
    }
    out
}

fn held_one(shard: &pb::AdminShardInfo) -> String {
    let (start, end) = (hex(&shard.range_start), hex(&shard.range_end));
    format!(
        "{}  keys from {start}\n       to {end}\n  {} entries, applied up to {}\n",
        held(std::slice::from_ref(shard)),
        shard.entry_count,
        shard.last_applied_log_index
    )
}

/// Run `call` on the first of the nodes that is there and holds `shard`. One that does not hold it
/// has attempted nothing.
fn on_a_holder<T, F>(
    nodes: &ServerTarget,
    shard: &str,
    call: impl Fn(tonic::transport::Channel) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    let asked = Asked {
        not_leader: Some(&format!("shard {shard} not found")),
        ..A_NODE
    };
    on_leader(nodes, &asked, call)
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
        Step::Held(tenant) => {
            let (at, got) = on_one_node(control, |channel| {
                let tenant_id = tenant.clone().unwrap_or_default();
                async move {
                    let ask = pb::ListShardsRequest { tenant_id };
                    Ok(Client::new(channel).list_shards(ask).await?.into_inner())
                }
            })?;
            let all: Vec<_> = got.shards.iter().map(held_as_json).collect();
            Ok(at.said(&held(&got.shards), json!({ "shards": all }), json))
        }
        Step::HeldOne(id) => {
            let (at, got) = on_one_node(control, |channel| {
                let shard_id = id.clone();
                async move {
                    let ask = pb::GetShardRequest { shard_id };
                    Ok(Client::new(channel).get_shard(ask).await?.into_inner())
                }
            })?;
            Ok(at.said(&held_one(&got), held_as_json(&got), json))
        }
        Step::Split(id) => {
            let made = on_a_holder(control, &id, |channel| {
                let shard_id = id.clone();
                async move {
                    let pivot_key = String::new();
                    let ask = pb::SplitShardRequest {
                        shard_id,
                        pivot_key,
                    };
                    Ok(Client::new(channel).split_shard(ask).await?.into_inner())
                }
            })?;
            let (left, right) = (made.left_shard_id, made.right_shard_id);
            Ok(if json {
                let value = json!({ "left_shard_id": left, "right_shard_id": right });
                format!("{value}\n")
            } else {
                format!("the lower half of the keys is in {left}, the upper one in {right}\n")
            })
        }
        Step::Merge(one, other) => {
            let made = on_leader(control, &A_NODE, |channel| {
                let ask = pb::MergeShardsRequest {
                    left_shard_id: one.clone(),
                    right_shard_id: other.clone(),
                };
                async move { Ok(Client::new(channel).merge_shards(ask).await?.into_inner()) }
            })?;
            let merged = made.merged_shard_id;
            Ok(if json {
                format!("{}\n", json!({ "merged_shard_id": merged }))
            } else {
                format!("the keys of both are in {merged}; the other one is closed\n")
            })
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
    fn the_words_about_one_shard() {
        const A: &str = "00000000-0000-0000-0000-00000000000a";
        const B: &str = "00000000-0000-0000-0000-00000000000b";
        let asked_at = |at: &str, words: &[&str]| {
            let all = ["--control", at, "--no-tls"];
            let all = words.iter().chain(&all).map(|w| (*w).to_owned());
            parse_one(&all.collect::<Vec<_>>()).map(|(step, _)| step)
        };
        let (a, b) = (|| A.to_owned(), || B.to_owned());
        for (words, step, is_of_one_node) in [
            (&["list"][..], Step::Held(None), true),
            (&["list", "--tenant", B], Step::Held(Some(b())), true),
            (&["show", A], Step::HeldOne(a()), true),
            (&["split", A], Step::Split(a()), false),
            (&["merge", A, B], Step::Merge(a(), b()), false),
        ] {
            assert_eq!(asked_at("h:1", words), Ok(step));
            let several = asked_at("h:1,h:2", words);
            assert_eq!(several.is_err(), is_of_one_node, "{words:?}");
        }
        for wrong in [
            &[][..],
            &["list", A],
            &["show"],
            &["show", "s1"],
            &["split"],
            &["split", A, B],
            // The server splits in the middle, whatever it is told.
            &["split", A, "--pivot", "7f"],
            &["merge", A],
            &["merge", A, B, A],
            &["merge", A, B, "--tenant", B],
            &["rebalance", A],
        ] {
            assert!(asked_at("h:1", wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn a_shard_is_shown_with_its_range() {
        let shard = pb::AdminShardInfo {
            shard_id: "s1".into(),
            range_start: vec![0; 2],
            range_end: vec![0x80, 0],
            maintenance: true,
            members: vec!["node-1".into(), "node-2".into()],
            ..Default::default()
        };
        let text = held_one(&shard);
        assert!(text.contains("VOTERS") && text.contains("node-1 node-2"));
        assert!(text.contains("to 8000"), "{text}");
        assert!(text.contains("in maintenance"), "{text}");
        assert_eq!(held_as_json(&shard)["range_end"], "8000");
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
