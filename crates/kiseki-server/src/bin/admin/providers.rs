//! `kiseki-admin identity-provider`: whose tokens say who somebody of the tenant is
//! (ADR-059 D2), for the tenant's admin.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::change_identity_providers_request as ask;
use pb::control_service_client::ControlServiceClient as Client;

use crate::idp_fetch::{Fetcher, Hosts};

use super::{flag_value, json_escape, on_control_leader, ServerFlags, ServerTarget};

/// What to do.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Print them.
    List,
    /// Enter or change one, with the key set in a file if one is named.
    Set {
        /// All but its keys.
        provider: pb::IdentityProvider,
        /// `-` is the standard input.
        keys: Option<String>,
        /// Fetch them from the provider instead.
        fetch: bool,
        /// Also keys that were taken away.
        bring_back: bool,
        /// The change that `list` showed. Empty: it is a new one.
        replaces: String,
    },
    /// Fetch the key set that it publishes now, from here, and take that.
    Sync {
        /// Whose.
        issuer: String,
    },
    /// Take the key set that it publishes now, from a file.
    Keys {
        /// Whose.
        issuer: String,
        /// `-` is the standard input.
        file: String,
    },
    /// What needs no file.
    Change(ask::Change),
}

const TAKES: &str = "identity-provider takes `list`, \
                     `set <issuer> --audience NAME [--keys FILE|--fetch-keys] \
                     [--replaces CHANGE]`, \
                     `sync <issuer>`, `keys <issuer> <file>`, `remove-key <issuer> <key id>`, \
                     `remove <issuer>` or `end-sessions <issuer>|--all`";

/// The words after `identity-provider`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut provider = pb::IdentityProvider::default();
    let (mut keys, mut all, mut about) = (None, false, false);
    let (mut bring_back, mut replaces, mut fetch) = (false, String::new(), false);
    let mut i = 0;
    while i < rest.len() {
        let word = rest[i].as_str();
        let of_set = [
            "--audience",
            "--groups-claim",
            "--group-prefix",
            "--require",
            "--keys",
            "--fetch-keys",
            "--bring-back",
            "--replaces",
        ];
        about |= of_set.contains(&word);
        match word {
            "--all" => all = true,
            "--audience" => provider.audience = flag_value(rest, &mut i)?,
            "--groups-claim" => provider.groups_claim = flag_value(rest, &mut i)?,
            "--group-prefix" => provider.group_prefix = flag_value(rest, &mut i)?,
            "--keys" => keys = Some(flag_value(rest, &mut i)?),
            "--fetch-keys" => fetch = true,
            "--bring-back" => bring_back = true,
            "--replaces" => replaces = flag_value(rest, &mut i)?,
            "--require" => {
                let asked = flag_value(rest, &mut i)?;
                let (claim, value) = asked.split_once('=').ok_or("--require takes CLAIM=VALUE")?;
                let (claim, value) = (claim.to_owned(), value.to_owned());
                provider.required.push(pb::RequiredClaim { claim, value });
            }
            word if !word.starts_with("--") => words.push(word),
            _ if flags.take(rest, &mut i)? => {}
            other => return Err(format!("unknown identity-provider option: {other}")),
        }
        i += 1;
    }
    let step = match (&words[..], all) {
        (["list"], false) => Step::List,
        (["set", issuer], false) => {
            if provider.audience.is_empty() {
                return Err("a provider needs --audience: whom its tokens are meant for".into());
            }
            if fetch && keys.is_some() {
                return Err("--keys and --fetch-keys are two ways to say the same".into());
            }
            provider.issuer = (*issuer).to_owned();
            about = false;
            Step::Set {
                provider,
                keys,
                fetch,
                bring_back,
                replaces,
            }
        }
        (["sync", issuer], false) => Step::Sync {
            issuer: (*issuer).to_owned(),
        },
        (["keys", issuer, file], false) => Step::Keys {
            issuer: (*issuer).to_owned(),
            file: (*file).to_owned(),
        },
        (["remove-key", issuer, key_id], false) => {
            let (issuer, key_id) = ((*issuer).to_owned(), (*key_id).to_owned());
            let key = ask::TakeAwayKey { issuer, key_id };
            Step::Change(ask::Change::TakeAwayKey(key))
        }
        (["remove", issuer], false) => {
            let issuer = (*issuer).to_owned();
            Step::Change(ask::Change::Remove(ask::Remove { issuer }))
        }
        // An empty issuer means all of them to the server, so it is not passed on.
        (["end-sessions", issuer], false) if !issuer.is_empty() => {
            let issuer = (*issuer).to_owned();
            Step::Change(ask::Change::EndSessions(ask::EndSessions { issuer }))
        }
        (["end-sessions"], true) => {
            Step::Change(ask::Change::EndSessions(ask::EndSessions::default()))
        }
        _ => return Err(TAKES.into()),
    };
    if about {
        return Err("--audience, --keys, --fetch-keys, --replaces, --bring-back and what says how to read a token go with `set`".into());
    }
    Ok((step, flags.target("identity-provider")?))
}

fn from_file(file: &str) -> Result<String, String> {
    let text = if file == "-" {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(file)
    };
    let text = text.map_err(|e| format!("{file}: {e}"))?;
    if text.trim().is_empty() {
        return Err(format!("{file}: there is no key set in it"));
    }
    Ok(text)
}

/// What the provider publishes now, asked from this machine.
fn fetched(issuer: &str) -> Result<String, String> {
    let ca = std::env::var_os("KISEKI_IDP_FETCH_CA");
    let ca = ca.map(std::fs::read).transpose();
    let ca = ca.map_err(|e| format!("KISEKI_IDP_FETCH_CA: {e}"))?;
    let fetcher = Fetcher::new(Hosts::Any, ca.as_deref())?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let set = runtime.block_on(fetcher.key_set(issuer));
    set.map_err(|e| format!("{issuer}: {e}"))
}

fn json_texts<'a>(texts: impl IntoIterator<Item = &'a String>) -> String {
    let quoted = texts.into_iter().map(|t| format!("\"{}\"", json_escape(t)));
    format!("[{}]", quoted.collect::<Vec<_>>().join(","))
}

fn shown(got: &pb::ListIdentityProvidersResponse, json: bool) -> String {
    let change = &got.change;
    let mut each = Vec::new();
    for entered in &got.providers {
        let provider = entered.provider.clone().unwrap_or_default();
        let required = provider.required.iter();
        let required: Vec<_> = required
            .map(|c| format!("{}={}", c.claim, c.value))
            .collect();
        if json {
            let texts = [
                ("issuer", &provider.issuer),
                ("audience", &provider.audience),
                ("groups_claim", &provider.groups_claim),
                ("group_prefix", &provider.group_prefix),
            ];
            let mut out = String::from("{");
            for (name, text) in texts {
                let _ = write!(out, r#""{name}":"{}","#, json_escape(text));
            }
            let lists = [
                ("required", &required),
                ("keys", &entered.key_ids),
                ("removed_keys", &entered.removed_key_ids),
            ];
            for (name, list) in lists {
                let _ = write!(out, r#""{name}":{},"#, json_texts(list));
            }
            let ended = entered.ended.map_or("null".into(), |at| at.to_string());
            let _ = write!(out, r#""ended":{ended}}}"#);
            each.push(out);
            continue;
        }
        let mut out = format!("{}\n", provider.issuer);
        let mut line = |name: &str, text: &str| {
            if !text.is_empty() {
                let _ = writeln!(out, "  {name:<14}{text}");
            }
        };
        line("audience", &provider.audience);
        line("groups claim", &provider.groups_claim);
        line("group prefix", &provider.group_prefix);
        line("required", &required.join(", "));
        line("keys", &entered.key_ids.join(", "));
        line("removed keys", &entered.removed_key_ids.join(", "));
        if let Some(at) = entered.ended {
            line("ended", &format!("what was issued before {at} (Unix time)"));
        }
        each.push(out);
    }
    if json {
        let (each, change) = (each.join(","), json_escape(change));
        return format!(r#"{{"change":"{change}","providers":[{each}]}}"#);
    }
    match (each.is_empty(), change.is_empty()) {
        (false, _) => format!("change {change}\n{}", each.concat()),
        (true, true) => "nobody entered an identity provider for the tenant\n".into(),
        (true, false) => "the tenant's identity providers were removed\n".into(),
    }
}

/// What the admin has to know about it now.
fn of_effect(change: &ask::Change) -> &'static str {
    match change {
        ask::Change::Enter(_) => {
            "Buckets without a list are not open to the whole tenant from now on, and stay \
             so if you remove the provider: `rights set` says who may do what. Only the native \
             API and mounts take a token yet: over S3 and NFS everybody has what a list \
             gives `anyone`.\n"
        }
        ask::Change::Remove(_) => {
            "Buckets without a list stay closed: `rights set` says who may do what.\n"
        }
        _ => "",
    }
}

/// Show or change the providers of the tenant whose admin's certificate this is.
pub fn run(step: Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    let mut seen = String::new();
    let change = match step {
        Step::List => {
            let got = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let ask = pb::ListIdentityProvidersRequest {};
                Ok(client.list_identity_providers(ask).await?.into_inner())
            })?;
            return Ok(shown(&got, json));
        }
        Step::Set {
            provider,
            keys,
            fetch,
            bring_back,
            replaces,
        } => {
            seen = replaces;
            let key_set = if fetch {
                Some(fetched(&provider.issuer)?)
            } else {
                keys.as_deref().map(from_file).transpose()?
            };
            ask::Change::Enter(ask::Enter {
                provider: Some(provider),
                key_set: key_set.unwrap_or_default(),
                bring_back,
            })
        }
        Step::Sync { issuer } => {
            let key_set = fetched(&issuer)?;
            ask::Change::Published(ask::Published { issuer, key_set })
        }
        Step::Keys { issuer, file } => {
            let key_set = from_file(&file)?;
            ask::Change::Published(ask::Published { issuer, key_set })
        }
        Step::Change(change) => change,
    };
    let effect = of_effect(&change);
    let asked = &pb::ChangeIdentityProvidersRequest {
        change: Some(change),
        replaces: seen,
    };
    let change = on_control_leader(control, |channel| async move {
        let mut client = Client::new(channel);
        let changed = client.change_identity_providers(asked.clone()).await?;
        Ok(changed.into_inner().change)
    })?;
    Ok(if json {
        format!(r#"{{"change":"{}"}}"#, json_escape(&change))
    } else {
        format!("set by change {change}\n{effect}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUER: &str = "https://login.example.org";

    fn asked(words: &[&str]) -> Result<Step, String> {
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(step, _)| step)
    }

    fn provider() -> pb::IdentityProvider {
        let required = |claim: &str, value: &str| pb::RequiredClaim {
            claim: claim.into(),
            value: value.into(),
        };
        pb::IdentityProvider {
            issuer: ISSUER.into(),
            audience: "kiseki".into(),
            groups_claim: "roles".into(),
            group_prefix: "hpc-".into(),
            required: vec![required("hd", "a=b"), required("email_verified", "true")],
        }
    }

    #[test]
    fn a_provider_is_said_in_words() {
        let words = [
            "set",
            ISSUER,
            "--audience",
            "kiseki",
            "--groups-claim",
            "roles",
            "--group-prefix",
            "hpc-",
            "--require",
            "hd=a=b",
            "--require",
            "email_verified=true",
            "--keys",
            "-",
        ];
        let set = |keys: Option<&str>| Step::Set {
            provider: provider(),
            keys: keys.map(str::to_owned),
            fetch: false,
            bring_back: false,
            replaces: String::new(),
        };
        assert_eq!(asked(&words), Ok(set(Some("-"))));
        assert_eq!(asked(&words[..12]), Ok(set(None)));
        let over = ["--replaces", "c1", "--bring-back"];
        let over = [&words[..], &over[..]].concat();
        let Ok(Step::Set {
            bring_back,
            replaces,
            ..
        }) = asked(&over)
        else {
            panic!("it sets one")
        };
        assert_eq!((bring_back, replaces.as_str()), (true, "c1"));
        assert_eq!(asked(&["list"]), Ok(Step::List));
        let keys = Step::Keys {
            issuer: ISSUER.into(),
            file: "f".into(),
        };
        assert_eq!(asked(&["keys", ISSUER, "f"]), Ok(keys));
        let end = |issuer: &str| {
            let issuer = issuer.to_owned();
            Ok(Step::Change(ask::Change::EndSessions(ask::EndSessions {
                issuer,
            })))
        };
        assert_eq!(asked(&["end-sessions", ISSUER]), end(ISSUER));
        let issuer = ISSUER.to_owned();
        assert_eq!(asked(&["sync", ISSUER]), Ok(Step::Sync { issuer }));
        let fetches = [&words[..12], &["--fetch-keys"]].concat();
        let Ok(Step::Set { keys, fetch, .. }) = asked(&fetches) else {
            panic!("it sets one")
        };
        assert_eq!((keys, fetch), (None, true));
        assert_eq!(asked(&["end-sessions", "--all"]), end(""));
    }

    #[test]
    fn what_is_not_said_in_full_is_refused() {
        for words in [
            &[][..],
            &["set", ISSUER],
            &["set", "--audience", "kiseki"],
            &["set", ISSUER, "--audience", "kiseki", "--require", "hd"],
            &["set", ISSUER, "--audience", "kiseki", "--all"],
            &["list", "--keys", "f"],
            &["keys", ISSUER, "f", "--replaces", "c1"],
            &["remove", ISSUER, "--audience", "kiseki"],
            &["keys", ISSUER],
            &["sync"],
            &["sync", ISSUER, "f"],
            &["sync", ISSUER, "--fetch-keys"],
            &[
                "set",
                ISSUER,
                "--audience",
                "kiseki",
                "--fetch-keys",
                "--keys",
                "f",
            ],
            &["remove-key", ISSUER],
            &["remove"],
            &["end-sessions"],
            &["end-sessions", ""],
            &["end-sessions", ISSUER, "--all"],
            &["list", "--force"],
        ] {
            assert!(asked(words).is_err(), "{words:?}");
        }
    }

    #[test]
    fn providers_are_shown() {
        let mut got = pb::ListIdentityProvidersResponse::default();
        assert!(shown(&got, false).starts_with("nobody entered"));
        got.change = "c1".into();
        assert!(shown(&got, false).contains("were removed"));
        got.providers = vec![pb::list_identity_providers_response::Entered {
            provider: Some(provider()),
            key_ids: vec!["k1".into(), "k\"2".into()],
            removed_key_ids: Vec::new(),
            ended: Some(7),
        }];
        let text = shown(&got, false);
        assert!(text.starts_with("change c1\n"), "{text}");
        assert!(
            text.contains("required      hd=a=b, email_verified=true\n"),
            "{text}"
        );
        assert!(!text.contains("removed keys"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&shown(&got, true)).unwrap();
        assert_eq!(json["providers"][0]["keys"][1], "k\"2");
        assert_eq!(json["providers"][0]["ended"], 7);
        assert_eq!(json["change"], "c1");
    }
}
