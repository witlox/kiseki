//! `kiseki-admin cache`: what clients may keep on their disks (ADR-031 §12 K5), for the tenant's
//! admin, or with `--cluster` for a cluster admin.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::{CacheField as Field, CacheMode, CachePolicy};

use super::{on_control_leader, quota, ServerFlags, ServerTarget};

/// What to do with the tenant's policy, or the cluster's.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    cluster: bool,
    /// `None`: show it. Else what is set, and what nobody has set any more.
    change: Option<(CachePolicy, Vec<Field>)>,
}

const TAKES: &str =
    "cache takes `show`, or `set <name>=<value>|default …`, where a name is enabled \
     (on or off), modes (pinned, organic and bypass, with commas between them), max-bytes (for one \
     mount, such as 10G), metadata-ttl (in milliseconds, 5000 at most) or staging (on or off); and \
     --cluster for the whole cluster";

const MODES: [(CacheMode, &str); 3] = [
    (CacheMode::Pinned, "pinned"),
    (CacheMode::Organic, "organic"),
    (CacheMode::Bypass, "bypass"),
];

const FIELDS: [(Field, &str); 5] = [
    (Field::Enabled, "enabled"),
    (Field::Modes, "modes"),
    (Field::MaxBytes, "max-bytes"),
    (Field::MetadataTtlMs, "metadata-ttl"),
    (Field::Staging, "staging"),
];

fn mode(name: &str) -> Option<i32> {
    let found = MODES.iter().find(|(_, of)| *of == name);
    found.map(|(mode, _)| (*mode).into())
}

fn switch(word: &str) -> Option<bool> {
    match word {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

fn change(words: &[&str]) -> Result<(CachePolicy, Vec<Field>), String> {
    let (mut set, mut unset) = (CachePolicy::default(), Vec::new());
    let mut seen = Vec::new();
    for word in words {
        let wrong = || format!("`{word}` cannot be set; {TAKES}");
        let (name, to) = word.split_once('=').ok_or_else(wrong)?;
        let field = FIELDS.iter().find(|(_, of)| *of == name);
        let (field, _) = *field.ok_or_else(wrong)?;
        if seen.contains(&field) {
            return Err(format!("`{name}` is there twice; {TAKES}"));
        }
        seen.push(field);
        if to == "default" {
            unset.push(field);
            continue;
        }
        match field {
            Field::Enabled => set.enabled = Some(switch(to).ok_or_else(wrong)?),
            Field::Staging => set.staging = Some(switch(to).ok_or_else(wrong)?),
            Field::MaxBytes => set.max_bytes = Some(quota::bytes(to).ok_or_else(wrong)?),
            Field::MetadataTtlMs => {
                set.metadata_ttl_ms = Some(to.parse().map_err(|_| wrong())?);
            }
            Field::Modes => {
                let modes = to.split(',').map(mode).collect::<Option<_>>();
                set.modes = modes.ok_or_else(wrong)?;
            }
            Field::Unspecified => return Err(wrong()),
        }
    }
    Ok((set, unset))
}

/// The words after `cache`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let (mut words, mut cluster) = (Vec::new(), false);
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--cluster" {
            cluster = true;
        } else if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown cache option: {}", rest[i]));
        }
        i += 1;
    }
    let change = match words[..] {
        ["show"] => None,
        ["set", ref all @ ..] if !all.is_empty() => Some(change(all)?),
        _ => return Err(TAKES.into()),
    };
    Ok((Step { cluster, change }, flags.target("cache")?))
}

/// What a policy says of each field, if it does.
fn read(policy: Option<&CachePolicy>) -> [Option<String>; 5] {
    let Some(policy) = policy else {
        return Default::default();
    };
    let word = |on: bool| if on { "on" } else { "off" }.to_owned();
    // No mode at all is what is left if the cluster and the tenant allow different ones.
    let modes: Vec<_> = MODES
        .iter()
        .filter(|(mode, _)| policy.modes.contains(&i32::from(*mode)))
        .map(|(_, name)| *name)
        .collect();
    [
        policy.enabled.map(word),
        (!modes.is_empty()).then(|| modes.join(",")),
        policy.max_bytes.map(|to| to.to_string()),
        policy.metadata_ttl_ms.map(|to| to.to_string()),
        policy.staging.map(word),
    ]
}

fn shown(got: &pb::GetCachePolicyResponse, json: bool) -> String {
    let (set, holds) = (read(got.set.as_ref()), read(got.in_force.as_ref()));
    let rows = FIELDS.iter().zip(set.into_iter().zip(holds));
    if json {
        let (mut own, mut all) = (serde_json::Map::new(), serde_json::Map::new());
        for ((_, name), (set, holds)) in rows {
            own.insert((*name).to_owned(), set.into());
            all.insert((*name).to_owned(), holds.into());
        }
        return serde_json::json!({ "set": own, "in_force": all }).to_string();
    }
    let line = |name: &str, own: &str, all: &str| format!("{name:<16}{own:<24}{all}\n");
    let mut text = line("", "set", "in force");
    for ((_, name), (set, holds)) in rows {
        let set = set.unwrap_or_else(|| "default".to_owned());
        text += &line(name, &set, &holds.unwrap_or_else(|| "none".to_owned()));
    }
    text
}

/// Show or change it, as the admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    let cluster = step.cluster;
    let Some((set, unset)) = &step.change else {
        let got = on_control_leader(control, |channel| async move {
            let ask = pb::GetCachePolicyRequest { cluster };
            let got = Client::new(channel).get_cache_policy(ask).await?;
            Ok(got.into_inner())
        })?;
        return Ok(shown(&got, json));
    };
    on_control_leader(control, |channel| async move {
        let ask = pb::SetCachePolicyRequest {
            cluster,
            set: Some(set.clone()),
            unset: unset.iter().map(|field| (*field).into()).collect(),
        };
        Client::new(channel).set_cache_policy(ask).await?;
        Ok(())
    })?;
    Ok(if json {
        r#"{"set":true}"#.into()
    } else {
        "set; a mount that is there stops within two minutes if it may keep nothing any more, and \
         takes the rest when it is made anew\n"
            .into()
    })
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
        let of = |cluster, change| Ok(Step { cluster, change });
        assert_eq!(asked(&["show"]), of(false, None));
        assert_eq!(asked(&["show", "--cluster"]), of(true, None));
        let all = CachePolicy {
            enabled: Some(true),
            modes: vec![CacheMode::Pinned.into(), CacheMode::Organic.into()],
            max_bytes: Some(20 << 30),
            metadata_ttl_ms: Some(100),
            staging: Some(false),
        };
        let words = [
            "set",
            "enabled=on",
            "modes=pinned,organic",
            "max-bytes=20G",
            "metadata-ttl=100",
            "staging=off",
        ];
        assert_eq!(asked(&words), of(false, Some((all, vec![]))));
        let words = ["--cluster", "set", "staging=default", "modes=default"];
        let unset = vec![Field::Staging, Field::Modes];
        let nothing = CachePolicy::default();
        assert_eq!(asked(&words), of(true, Some((nothing, unset))));
        for wrong in [
            &["set"][..],
            &["set", "enabled"],
            &["set", "enabled=yes"],
            &["set", "modes="],
            &["set", "modes=pinned,"],
            &["set", "modes=all"],
            &["set", "max-bytes=many"],
            &["set", "metadata-ttl=5s"],
            &["set", "staging=on", "staging=default"],
            &["set", "ttl=1"],
            &["show", "it"],
            &["show", "--all"],
            &[],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    /// Whoever set nothing sees that, and what holds all the same.
    #[test]
    fn what_is_set_and_what_holds_can_be_read() {
        let got = pb::GetCachePolicyResponse {
            set: Some(CachePolicy {
                max_bytes: Some(7),
                ..CachePolicy::default()
            }),
            in_force: Some(CachePolicy {
                enabled: Some(true),
                modes: vec![],
                max_bytes: Some(5),
                metadata_ttl_ms: Some(5000),
                staging: Some(false),
            }),
        };
        let text = shown(&got, false);
        let rows: Vec<Vec<_>> = text
            .lines()
            .map(|l| l.split_whitespace().collect())
            .collect();
        assert_eq!(
            rows[1..],
            [
                ["enabled", "default", "on"],
                ["modes", "default", "none"],
                ["max-bytes", "7", "5"],
                ["metadata-ttl", "default", "5000"],
                ["staging", "default", "off"],
            ]
        );
        let json: serde_json::Value = serde_json::from_str(&shown(&got, true)).unwrap();
        assert_eq!(json["set"]["max-bytes"], "7");
        assert_eq!(json["set"]["enabled"], serde_json::Value::Null);
        assert_eq!(json["in_force"]["staging"], "off");
    }
}
