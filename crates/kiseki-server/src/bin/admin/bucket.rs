//! `kiseki-admin bucket make`: a bucket that begins with several shards, for the tenant's admin
//! (`I-L10`, ADR-033 §1a). The bounds for it are `shards bounds`.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;

use super::{namespace_of, on_control_leader, ServerFlags, ServerTarget};

const TAKES: &str = "bucket takes `make <name> shards=N [keep]`";

/// What to make.
#[derive(Clone, Debug, PartialEq)]
pub struct Make {
    name: String,
    shards: u32,
    /// Its shards are not merged by themselves.
    keep: bool,
}

/// The words after `bucket`.
pub fn parse(rest: &[String]) -> Result<(Make, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown bucket option: {}", rest[i]));
        }
        i += 1;
    }
    let (name, shards, keep) = match words[..] {
        ["make", name, shards] => (name, shards, false),
        ["make", name, shards, "keep"] => (name, shards, true),
        _ => return Err(TAKES.into()),
    };
    let number = shards.strip_prefix("shards=").ok_or(TAKES)?;
    let shards = number.parse().ok().filter(|shards| *shards > 0);
    let make = Make {
        name: name.to_owned(),
        shards: shards.ok_or_else(|| format!("`{number}`: not a number above 0; {TAKES}"))?,
        keep,
    };
    Ok((make, flags.target("bucket")?))
}

/// Whether so many can be made as were asked for. The server makes no fewer than the lowest, and
/// a bucket cannot be deleted: nobody is to get more than they wanted by surprise.
fn as_asked(shards: u32, bounds: Option<pb::ShardBounds>) -> Result<(), String> {
    match bounds {
        Some(pb::ShardBounds { min, .. }) if shards < min => Err(format!(
            "nothing was made: a bucket of your tenant has at least {min} shards; ask for shards={min}"
        )),
        // The server says what is wrong with others.
        _ => Ok(()),
    }
}

fn as_json(made: &pb::MakeBucketResponse, is_kept: bool) -> String {
    let id = made.namespace_id.as_ref();
    let id = id.map_or("", |id| id.value.as_str());
    let without = made.without_leader.iter();
    let without: Vec<_> = without.map(|shard| format!(r#""{shard}""#)).collect();
    let after = made.merged_after_hours.filter(|_| !is_kept);
    let after = after.map_or_else(|| "null".to_owned(), |hours| hours.to_string());
    format!(
        r#"{{"namespace_id":"{id}","shards":{},"without_leader":[{}],"kept":{is_kept},"merged_after_hours":{after}}}"#,
        made.shards,
        without.join(",")
    )
}

fn as_text(name: &str, made: &pb::MakeBucketResponse, is_kept: bool) -> String {
    use std::fmt::Write as _;
    let mut text = format!("bucket {name} is made, with {} shards\n", made.shards);
    if !made.without_leader.is_empty() {
        let _ = writeln!(
            text,
            "these have no leader yet, and take no write until they have one: {}",
            made.without_leader.join(" ")
        );
    }
    if made.shards > 1 {
        text += "a rename between two shards fails (EXDEV), so do not mount it as a file system\n";
        match made.merged_after_hours {
            _ if is_kept => text += "its shards are kept\n",
            Some(hours) => {
                let _ = writeln!(
                    text,
                    "the cluster can merge its shards if they are quiet for {hours} hours; \
                     `shards keep {name} on` keeps them"
                );
            }
            None => text += "the cluster merges no shards by itself now\n",
        }
    }
    text
}

/// It is there, and the second request failed.
fn not_kept(name: &str, made: &pb::MakeBucketResponse, why: &str) -> String {
    let made = as_text(name, made, false);
    format!("{made}but its shards are not kept: {why}\nask again with `shards keep {name} on`")
}

/// Make it, as the admin whose certificate this is.
pub fn run(asked: &Make, control: &ServerTarget, json: bool) -> Result<String, String> {
    let Make { name, shards, keep } = asked;
    let bounds = on_control_leader(control, |channel| async move {
        let ask = pb::GetShardBoundsRequest::default();
        let got = Client::new(channel).get_shard_bounds(ask).await?;
        Ok(got.into_inner().bounds)
    })?;
    as_asked(*shards, bounds)?;
    let made = on_control_leader(control, |channel| async move {
        let ask = pb::MakeBucketRequest {
            name: name.clone(),
            shards: *shards,
        };
        Ok(Client::new(channel).make_bucket(ask).await?.into_inner())
    })?;
    if *keep {
        let kept = on_control_leader(control, |channel| async move {
            let ask = pb::KeepShardsRequest {
                namespace_id: Some(namespace_of(name)),
                below_pct: Some(0),
            };
            Client::new(channel).keep_shards(ask).await?;
            Ok(())
        });
        kept.map_err(|why| not_kept(name, &made, &why))?;
    }
    Ok(if json {
        as_json(&made, *keep)
    } else {
        as_text(name, &made, *keep)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(words: &[&str]) -> Result<Make, String> {
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(make, _)| make)
    }

    #[test]
    fn the_words_say_what_to_make() {
        for (words, keep) in [
            (&["make", "trials", "shards=6"][..], false),
            (&["make", "trials", "shards=6", "keep"], true),
        ] {
            let name = "trials".to_owned();
            let shards = 6;
            assert_eq!(asked(words), Ok(Make { name, shards, keep }));
        }
        for wrong in [
            &["make"][..],
            &["make", "trials"],
            &["make", "trials", "6"],
            &["make", "trials", "shards=0"],
            &["make", "trials", "shards=many"],
            &["make", "trials", "keep", "shards=6"],
            &["make", "trials", "shards=6", "kept"],
            &["trials", "shards=6"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn nobody_gets_more_shards_than_they_asked_for() {
        let bounds = |min| Some(pb::ShardBounds { min, max: 64 });
        assert_eq!(as_asked(3, bounds(3)), Ok(()));
        assert_eq!(as_asked(3, None), Ok(()), "the server refuses it");
        assert_eq!(as_asked(65, bounds(3)), Ok(()), "that too");
        let refused = as_asked(2, bounds(3)).unwrap_err();
        assert!(refused.contains("ask for shards=3"), "{refused}");
    }

    #[test]
    fn what_was_made_is_told() {
        let mut made = pb::MakeBucketResponse {
            namespace_id: Some(namespace_of("trials")),
            shards: 2,
            without_leader: Vec::new(),
            merged_after_hours: Some(24),
        };
        let id = namespace_of("trials").value;
        let json = format!(
            r#"{{"namespace_id":"{id}","shards":2,"without_leader":[],"kept":false,"merged_after_hours":24}}"#
        );
        assert_eq!(as_json(&made, false), json);
        let kept = json.replace("false", "true").replace("24", "null");
        assert_eq!(as_json(&made, true), kept);
        let text = as_text("trials", &made, false);
        assert!(text.contains("quiet for 24 hours") && text.contains("EXDEV"));
        assert!(!text.contains("no leader"));
        assert!(as_text("trials", &made, true).contains("are kept"));
        made.merged_after_hours = None;
        made.without_leader = vec!["a".into(), "b".into()];
        let text = as_text("trials", &made, false);
        assert!(text.contains("merges no shards") && text.contains("one: a b\n"));
        assert!(as_json(&made, false).contains(r#""without_leader":["a","b"]"#));
        made.shards = 1;
        assert!(!as_text("trials", &made, false).contains("EXDEV"));
    }

    /// Whoever asks again for the bucket would only hear that the name is taken.
    #[test]
    fn a_bucket_that_is_not_kept_is_made_all_the_same() {
        let made = pb::MakeBucketResponse {
            shards: 3,
            merged_after_hours: Some(24),
            ..Default::default()
        };
        let text = not_kept("trials", &made, "no answer");
        for says in [
            "bucket trials is made, with 3 shards",
            "quiet for 24 hours",
            "not kept: no answer",
            "`shards keep trials on`",
        ] {
            assert!(text.contains(says), "{says}: {text}");
        }
    }
}
