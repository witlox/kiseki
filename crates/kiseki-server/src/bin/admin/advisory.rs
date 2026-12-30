//! `kiseki-admin advisory`: whether the advisory service is on, and how much a tenant may ask of it
//! (ADR-021 §14), for the tenant's admin, or with `--cluster` for a cluster admin.

use kiseki_control::advisory_policy::Amount;
use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::{AdvisoryAmount, AdvisoryServiceState as State, Priority, WorkloadProfile};

use super::{on_control_leader, ServerFlags, ServerTarget};

/// What to do with the tenant's policy, or the cluster's.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    cluster: bool,
    what: What,
}

#[derive(Clone, Debug, PartialEq)]
enum What {
    Show,
    State(State),
    /// `None` is the default.
    Limits(Vec<(AdvisoryAmount, Option<u64>)>),
    /// `None`: as it is. [`Priority::Unspecified`] and no profile are the default.
    Bounds(Option<Priority>, Option<Vec<WorkloadProfile>>),
}

const TAKES: &str = "advisory takes `show`, `state enabled|draining|disabled`, \
     `limits <name>=<number>|default …`, where a name is hints, workflows, phases, prefetch-bytes or \
     subscriptions, or `allow priority=interactive|batch|bulk|default profiles=<name>,…|default`, \
     where a name is ai-training, ai-inference, hpc-checkpoint, batch-etl or interactive; and \
     --cluster for the whole cluster";

const PRIORITIES: [(Priority, &str); 3] = [
    (Priority::Interactive, "interactive"),
    (Priority::Batch, "batch"),
    (Priority::Bulk, "bulk"),
];

const PROFILES: [(WorkloadProfile, &str); 5] = [
    (WorkloadProfile::AiTraining, "ai-training"),
    (WorkloadProfile::AiInference, "ai-inference"),
    (WorkloadProfile::HpcCheckpoint, "hpc-checkpoint"),
    (WorkloadProfile::BatchEtl, "batch-etl"),
    (WorkloadProfile::Interactive, "interactive"),
];

/// Which of `all` has this name.
fn named<T: Copy>(all: &[(T, &str)], name: &str) -> Option<T> {
    all.iter().find(|(_, of)| *of == name).map(|(one, _)| *one)
}

fn name_of<T: PartialEq>(all: &[(T, &'static str)], one: &T) -> &'static str {
    let found = all.iter().find(|(of, _)| of == one);
    found.map_or("unknown", |(_, name)| *name)
}

const STATES: [(State, &str); 3] = [
    (State::Enabled, "enabled"),
    (State::Draining, "draining"),
    (State::Disabled, "disabled"),
];

const AMOUNTS: [(AdvisoryAmount, Amount); 5] = [
    (AdvisoryAmount::HintsPerSecond, Amount::HintsPerSec),
    (AdvisoryAmount::Workflows, Amount::Workflows),
    (AdvisoryAmount::Phases, Amount::Phases),
    (
        AdvisoryAmount::PrefetchBytesPerSecond,
        Amount::PrefetchBytesPerSec,
    ),
    (AdvisoryAmount::Subscriptions, Amount::Subscriptions),
];

fn limit(word: &str) -> Result<(AdvisoryAmount, Option<u64>), String> {
    let wrong = || format!("`{word}` is no limit; {TAKES}");
    let (name, value) = word.split_once('=').ok_or_else(wrong)?;
    let amount = AMOUNTS.iter().find(|(_, amount)| amount.name() == name);
    let (amount, _) = amount.ok_or_else(wrong)?;
    let value = match value {
        "default" => None,
        number => Some(number.parse().map_err(|_| wrong())?),
    };
    Ok((*amount, value))
}

fn bounds(words: &[&str]) -> Result<What, String> {
    let (mut priority, mut profiles) = (None, None);
    for word in words {
        let wrong = || format!("`{word}` is no bound; {TAKES}");
        match word.split_once('=') {
            Some(("priority", to)) if priority.is_none() => {
                priority = Some(match to {
                    "default" => Priority::Unspecified,
                    to => named(&PRIORITIES, to).ok_or_else(wrong)?,
                });
            }
            Some(("profiles", to)) if profiles.is_none() => {
                profiles = Some(match to {
                    "default" => Vec::new(),
                    to => to
                        .split(',')
                        .map(|name| named(&PROFILES, name).ok_or_else(wrong))
                        .collect::<Result<_, _>>()?,
                });
            }
            _ => return Err(wrong()),
        }
    }
    Ok(What::Bounds(priority, profiles))
}

/// The words after `advisory`.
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
            return Err(format!("unknown advisory option: {}", rest[i]));
        }
        i += 1;
    }
    let what = match words[..] {
        ["show"] => What::Show,
        ["state", word] => {
            let state = STATES.iter().find(|(_, name)| *name == word);
            What::State(state.ok_or(TAKES)?.0)
        }
        ["limits", ref all @ ..] if !all.is_empty() => What::Limits(
            all.iter()
                .map(|word| limit(word))
                .collect::<Result<_, _>>()?,
        ),
        ["allow", ref all @ ..] if !all.is_empty() => bounds(all)?,
        _ => return Err(TAKES.into()),
    };
    Ok((Step { cluster, what }, flags.target("advisory")?))
}

/// The state, and each amount with its name.
fn read(policy: Option<&pb::AdvisoryPolicy>) -> (&'static str, Vec<(&'static str, u64)>) {
    let Some(policy) = policy else {
        return ("unknown", Vec::new());
    };
    let state = STATES.iter().find(|(state, _)| *state == policy.state());
    let amounts = policy.limits.iter().filter_map(|limit| {
        let amount = AMOUNTS.iter().find(|(of, _)| *of == limit.amount())?;
        Some((amount.1.name(), limit.value?))
    });
    (state.map_or("unknown", |of| of.1), amounts.collect())
}

/// The highest priority and the profiles, if they are set.
type Allowed = (Option<&'static str>, Option<Vec<&'static str>>);

fn allowed(policy: Option<&pb::AdvisoryPolicy>) -> Allowed {
    let Some(policy) = policy else {
        return (None, None);
    };
    let priority = Some(policy.priority()).filter(|to| *to != Priority::Unspecified);
    let names = |all: &pb::AdvisoryProfiles| {
        let all = all.profiles();
        all.map(|one| name_of(&PROFILES, &one)).collect()
    };
    (
        priority.map(|to| name_of(&PRIORITIES, &to)),
        policy.profiles.as_ref().map(names),
    )
}

fn shown(got: &pb::GetAdvisoryPolicyResponse, json: bool) -> String {
    let (set, holds) = (read(got.set.as_ref()), read(got.in_force.as_ref()));
    let (own, all) = (allowed(got.set.as_ref()), allowed(got.in_force.as_ref()));
    if json {
        type Read<'a> = (&'a str, Vec<(&'a str, u64)>);
        let one = |(state, amounts): &Read<'_>, (priority, profiles): &Allowed| {
            let amounts: serde_json::Map<_, _> = amounts
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).into()))
                .collect();
            serde_json::json!({
                "state": state, "limits": amounts, "priority": priority, "profiles": profiles,
            })
        };
        return serde_json::json!({ "set": one(&set, &own), "in_force": one(&holds, &all) })
            .to_string();
    }
    let mut rows = vec![
        ["", "set", "in force"].map(str::to_owned),
        ["state", set.0, holds.0].map(str::to_owned),
    ];
    for (name, value) in &holds.1 {
        let own = set.1.iter().find(|(of, _)| of == name);
        let own = own.map_or_else(|| "default".to_owned(), |(_, value)| value.to_string());
        rows.push([(*name).to_owned(), own, value.to_string()]);
    }
    if let Some(all) = all.0 {
        let own = own.0.unwrap_or("default");
        rows.push(["priority", own, all].map(str::to_owned));
    }
    // One in a line: together they are too wide.
    let has = |of: &Option<Vec<&str>>, name| of.as_ref().map(|all| all.contains(&name));
    let word = |is_allowed| if is_allowed { "yes" } else { "no" };
    for (_, name) in PROFILES.iter().filter(|_| all.1.is_some()) {
        let own = has(&own.1, name).map_or("default", word);
        let all = has(&all.1, name).map_or("unknown", word);
        rows.push([format!("profile {name}"), own.to_owned(), all.to_owned()]);
    }
    let line = |[name, own, all]: &[String; 3]| format!("{name:<24}{own:<16}{all}\n");
    rows.iter().map(line).collect::<Vec<_>>().concat()
}

/// Show or change it, as the admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    let cluster = step.cluster;
    match &step.what {
        What::Show => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::GetAdvisoryPolicyRequest { cluster };
                let got = Client::new(channel).get_advisory_policy(ask).await?;
                Ok(got.into_inner())
            })?;
            return Ok(shown(&got, json));
        }
        What::State(state) => on_control_leader(control, |channel| async move {
            let state = i32::from(*state);
            let ask = pb::SetAdvisoryStateRequest { cluster, state };
            Client::new(channel).set_advisory_state(ask).await?;
            Ok(())
        })?,
        What::Limits(limits) => on_control_leader(control, |channel| async move {
            let limits = limits.iter().map(|(amount, value)| pb::AdvisoryLimit {
                amount: i32::from(*amount),
                value: *value,
            });
            let limits = limits.collect();
            let ask = pb::SetAdvisoryLimitsRequest { cluster, limits };
            Client::new(channel).set_advisory_limits(ask).await?;
            Ok(())
        })?,
        What::Bounds(priority, profiles) => on_control_leader(control, |channel| async move {
            let profiles = profiles.as_ref().map(|all| pb::AdvisoryProfiles {
                profiles: all.iter().map(|one| (*one).into()).collect(),
            });
            let ask = pb::SetAdvisoryBoundsRequest {
                cluster,
                priority: priority.map(Into::into),
                profiles,
            };
            Client::new(channel).set_advisory_bounds(ask).await?;
            Ok(())
        })?,
    }
    Ok(if json {
        r#"{"set":true}"#.into()
    } else {
        "set; a node that is cut off may take up to a minute\n".into()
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
        let of = |cluster, what| Ok(Step { cluster, what });
        assert_eq!(asked(&["show"]), of(false, What::Show));
        assert_eq!(asked(&["show", "--cluster"]), of(true, What::Show));
        let draining = What::State(State::Draining);
        assert_eq!(asked(&["state", "draining"]), of(false, draining));
        let limits = vec![
            (AdvisoryAmount::HintsPerSecond, Some(5)),
            (AdvisoryAmount::PrefetchBytesPerSecond, None),
        ];
        let words = ["--cluster", "limits", "hints=5", "prefetch-bytes=default"];
        assert_eq!(asked(&words), of(true, What::Limits(limits)));
        let bounds = What::Bounds(
            Some(Priority::Batch),
            Some(vec![WorkloadProfile::AiTraining, WorkloadProfile::BatchEtl]),
        );
        let words = ["allow", "priority=batch", "profiles=ai-training,batch-etl"];
        assert_eq!(asked(&words), of(false, bounds));
        let bounds = What::Bounds(None, Some(vec![]));
        assert_eq!(asked(&["allow", "profiles=default"]), of(false, bounds));
        let bounds = What::Bounds(Some(Priority::Unspecified), None);
        assert_eq!(asked(&["allow", "priority=default"]), of(false, bounds));
        for wrong in [
            &["allow"][..],
            &["allow", "priority"],
            &["allow", "priority=high"],
            &["allow", "priority=bulk", "priority=batch"],
            &["allow", "profiles="],
            &["allow", "profiles=ai-training,"],
            &["allow", "bulk"],
            &["state", "off"],
            &["state"],
            &["limits"],
            &["limits", "hints"],
            &["limits", "hints=-1"],
            &["limits", "hint=1"],
            &["show", "--all"],
            &[],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    /// Whoever set nothing sees that, and what holds all the same.
    #[test]
    fn what_is_set_and_what_holds_can_be_read() {
        let policy = |state: State, value| pb::AdvisoryPolicy {
            state: state.into(),
            limits: vec![pb::AdvisoryLimit {
                amount: AdvisoryAmount::Workflows.into(),
                value,
            }],
            ..pb::AdvisoryPolicy::default()
        };
        let mut got = pb::GetAdvisoryPolicyResponse {
            set: Some(policy(State::Enabled, Some(9))),
            in_force: Some(policy(State::Disabled, Some(2))),
        };
        let lines = |got: &_| -> Vec<Vec<String>> {
            let text = shown(got, false);
            let words = |line: &str| line.split_whitespace().map(str::to_owned).collect();
            text.lines().skip(1).map(words).collect()
        };
        assert_eq!(
            lines(&got),
            [["state", "enabled", "disabled"], ["workflows", "9", "2"]]
        );
        assert_eq!(
            shown(&got, true),
            r#"{"in_force":{"limits":{"workflows":2},"priority":null,"profiles":null,"state":"disabled"},"set":{"limits":{"workflows":9},"priority":null,"profiles":null,"state":"enabled"}}"#
        );
        got.set = Some(policy(State::Enabled, None));
        assert_eq!(lines(&got)[1], ["workflows", "default", "2"]);

        let holds = got.in_force.as_mut().unwrap();
        holds.set_priority(Priority::Batch);
        holds.profiles = Some(pb::AdvisoryProfiles {
            profiles: vec![WorkloadProfile::BatchEtl.into()],
        });
        let all = lines(&got);
        assert_eq!(all[2], ["priority", "default", "batch"]);
        assert_eq!(all[3], ["profile", "ai-training", "default", "no"]);
        assert_eq!(all[6], ["profile", "batch-etl", "default", "yes"]);
        got.set.as_mut().unwrap().profiles = Some(pb::AdvisoryProfiles::default());
        assert_eq!(lines(&got)[6], ["profile", "batch-etl", "no", "yes"]);
        let json = shown(&got, true);
        assert!(
            json.contains(r#""priority":"batch","profiles":["batch-etl"]"#),
            "{json}"
        );
    }
}
