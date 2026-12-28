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
        /// Also if its names then mean other people.
        means_others: bool,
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
    /// Enter the keys of the services that people get Kerberos tickets for.
    Keytab {
        /// Whose realm they are of.
        issuer: String,
        /// `-` is the standard input.
        file: String,
    },
    /// What needs no file.
    Change(ask::Change),
}

const TAKES: &str = "identity-provider takes `list`, \
                     `set <issuer> --audience NAME [--keys FILE|--fetch-keys] \
                     [--realm REALM] [--replaces CHANGE]`, \
                     `sync <issuer>`, `keys <issuer> <file>`, `remove-key <issuer> <key id>`, \
                     `keytab <issuer> <file>`, \
                     `remove-service-key <issuer> nfs/<name> [--version N]`, \
                     `remove <issuer>` or `end-sessions <issuer>|--all`";

/// The words after `identity-provider`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut provider = pb::IdentityProvider::default();
    let (mut keys, mut all, mut about) = (None, false, false);
    let (mut bring_back, mut replaces, mut fetch) = (false, String::new(), false);
    let (mut means_others, mut version) = (false, None);
    let mut realm = pb::KerberosRealm::default();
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
            "--subject-claim",
            "--realm",
            "--realm-in-subject",
            "--ignores-case",
            "--means-others",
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
            "--means-others" => means_others = true,
            "--subject-claim" => provider.subject_claim = flag_value(rest, &mut i)?,
            "--realm" => realm.name = flag_value(rest, &mut i)?,
            "--realm-in-subject" => realm.in_subject = true,
            "--ignores-case" => realm.ignores_case = true,
            "--version" => {
                let asked = flag_value(rest, &mut i)?;
                let asked = asked.parse::<u32>();
                version = Some(asked.map_err(|_| "--version takes the number of a key")?);
            }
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
            if realm != pb::KerberosRealm::default() {
                if realm.name.is_empty() {
                    return Err("--realm-in-subject and --ignores-case are about a --realm".into());
                }
                provider.realm = Some(realm);
            }
            provider.issuer = (*issuer).to_owned();
            about = false;
            Step::Set {
                provider,
                keys,
                fetch,
                bring_back,
                means_others,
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
        (["keytab", issuer, file], false) => Step::Keytab {
            issuer: (*issuer).to_owned(),
            file: (*file).to_owned(),
        },
        (["remove-service-key", issuer, service], false) => {
            let keys = ask::TakeAwayServiceKeys {
                issuer: (*issuer).to_owned(),
                service: (*service).to_owned(),
                version: version.take(),
            };
            Step::Change(ask::Change::TakeAwayServiceKeys(keys))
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
    if version.is_some() {
        return Err("--version goes with `remove-service-key`".into());
    }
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

/// The keytab as it is sent. This program ends then, and its memory with it.
fn keytab_from(file: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let read = if file == "-" {
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes).map(drop)
    } else {
        std::fs::read(file).map(|read| bytes = read)
    };
    read.map(|()| bytes).map_err(|e| format!("{file}: {e}"))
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

fn json_services(services: &[pb::KerberosService]) -> String {
    let each = services.iter().map(|service| {
        let key = |key: &pb::kerberos_service::Key| {
            let kind = json_escape(&key.kind);
            format!(r#"{{"version":{},"kind":"{kind}"}}"#, key.version)
        };
        let keys: Vec<_> = service.keys.iter().map(key).collect();
        let (name, keys) = (json_escape(&service.name), keys.join(","));
        format!(r#"{{"name":"{name}","keys":[{keys}]}}"#)
    });
    format!("[{}]", each.collect::<Vec<_>>().join(","))
}

/// In words, whom a ticket of `realm` names.
fn about_realm(realm: &pb::KerberosRealm) -> String {
    let subject = if realm.in_subject {
        "name@REALM"
    } else {
        "name"
    };
    let case = if realm.ignores_case {
        ", in lower case only"
    } else {
        ""
    };
    format!("{} (somebody is {subject}{case})", realm.name)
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
                ("subject_claim", &provider.subject_claim),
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
            let realm = provider.realm.map_or("null".to_owned(), |realm| {
                format!(
                    r#"{{"name":"{}","in_subject":{},"ignores_case":{}}}"#,
                    json_escape(&realm.name),
                    realm.in_subject,
                    realm.ignores_case
                )
            });
            let services = json_services(&entered.services);
            let _ = write!(out, r#""realm":{realm},"services":{services},"#);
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
        line("subject claim", &provider.subject_claim);
        line("groups claim", &provider.groups_claim);
        line("group prefix", &provider.group_prefix);
        line("required", &required.join(", "));
        line("keys", &entered.key_ids.join(", "));
        line("removed keys", &entered.removed_key_ids.join(", "));
        if let Some(realm) = &provider.realm {
            line("realm", &about_realm(realm));
        }
        for service in &entered.services {
            let key = |key: &pb::kerberos_service::Key| format!("{} {}", key.version, key.kind);
            let keys: Vec<_> = service.keys.iter().map(key).collect();
            line("service", &format!("{}: {}", service.name, keys.join(", ")));
        }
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
            "`rights set` says who may do what: without a list a bucket is open to nobody. \
             The native API and mounts take a token, S3 trades one for a key, and NFS for a \
             certificate (`kiseki-client nfs-certificate`).\n"
        }
        ask::Change::Keytab(_) => {
            "Whoever has these keys can be anybody of the realm: delete the file. The nodes use \
             them within a minute. Take the old ones away with `remove-service-key` when the \
             longest ticket made with them is over.\n"
        }
        ask::Change::Remove(_) => {
            "Nobody can show who they are by it any more: they have what a list gives \
             `anyone`.\n"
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
            means_others,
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
                means_others,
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
        Step::Keytab { issuer, file } => {
            let keytab = keytab_from(&file)?;
            ask::Change::Keytab(ask::Keytab { issuer, keytab })
        }
        Step::Change(change) => change,
    };
    let effect = of_effect(&change);
    let asked = &pb::ChangeIdentityProvidersRequest {
        change: Some(change),
        replaces: seen,
    };
    let changed = on_control_leader(control, |channel| async move {
        let mut client = Client::new(channel);
        let changed = client.change_identity_providers(asked.clone()).await?;
        Ok(changed.into_inner())
    })?;
    let (change, left_out) = (changed.change, changed.left_out);
    Ok(if json {
        let (change, left_out) = (json_escape(&change), json_texts(&left_out));
        format!(r#"{{"change":"{change}","left_out":{left_out}}}"#)
    } else {
        let left_out = left_out.iter().map(|why| format!("not used: {why}\n"));
        let left_out: String = left_out.collect();
        format!("set by change {change}\n{left_out}{effect}")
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
            ..pb::IdentityProvider::default()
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
            means_others: false,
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
    fn a_realm_and_its_keys_are_said_in_words() {
        let words = [
            "set",
            ISSUER,
            "--audience",
            "kiseki",
            "--subject-claim",
            "login",
            "--realm",
            "EXAMPLE.ORG",
            "--realm-in-subject",
            "--ignores-case",
            "--means-others",
        ];
        let Ok(Step::Set {
            provider,
            means_others,
            ..
        }) = asked(&words)
        else {
            panic!("it sets one")
        };
        assert!(means_others);
        let realm = pb::KerberosRealm {
            name: "EXAMPLE.ORG".into(),
            in_subject: true,
            ignores_case: true,
        };
        let says = (provider.subject_claim.as_str(), provider.realm);
        assert_eq!(says, ("login", Some(realm)));
        let Ok(Step::Set { provider, .. }) = asked(&words[..8]) else {
            panic!("it sets one")
        };
        let realm = provider.realm.unwrap();
        assert!(!realm.in_subject && !realm.ignores_case);

        let (issuer, file) = (ISSUER.to_owned(), "f".to_owned());
        let keytab = Step::Keytab { issuer, file };
        assert_eq!(asked(&["keytab", ISSUER, "f"]), Ok(keytab));
        let take = |version| {
            Ok(Step::Change(ask::Change::TakeAwayServiceKeys(
                ask::TakeAwayServiceKeys {
                    issuer: ISSUER.into(),
                    service: "nfs/a".into(),
                    version,
                },
            )))
        };
        let words = ["remove-service-key", ISSUER, "nfs/a", "--version", "3"];
        assert_eq!(asked(&words), take(Some(3)));
        assert_eq!(asked(&words[..3]), take(None));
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
            &["set", ISSUER, "--audience", "kiseki", "--ignores-case"],
            &["set", ISSUER, "--audience", "kiseki", "--version", "3"],
            &["remove", ISSUER, "--realm", "A"],
            &["keytab", ISSUER],
            &["remove-service-key", ISSUER],
            &["remove-service-key", ISSUER, "nfs/a", "--version", "x"],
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
            services: vec![pb::KerberosService {
                name: "nfs/a".into(),
                keys: vec![pb::kerberos_service::Key {
                    version: 3,
                    kind: "aes".into(),
                }],
            }],
        }];
        let realm = pb::KerberosRealm {
            name: "EXAMPLE.ORG".into(),
            in_subject: true,
            ignores_case: true,
        };
        got.providers[0].provider.as_mut().unwrap().realm = Some(realm);
        let text = shown(&got, false);
        assert!(text.starts_with("change c1\n"), "{text}");
        assert!(
            text.contains("required      hd=a=b, email_verified=true\n"),
            "{text}"
        );
        assert!(!text.contains("removed keys"), "{text}");
        let realm = "realm         EXAMPLE.ORG (somebody is name@REALM, in lower case only)\n";
        assert!(text.contains(realm), "{text}");
        assert!(text.contains("service       nfs/a: 3 aes\n"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&shown(&got, true)).unwrap();
        assert_eq!(json["providers"][0]["keys"][1], "k\"2");
        assert_eq!(json["providers"][0]["ended"], 7);
        assert_eq!(json["change"], "c1");
        let one = &json["providers"][0];
        assert_eq!(one["realm"]["name"], "EXAMPLE.ORG");
        assert_eq!(one["services"][0]["keys"][0]["version"], 3);
    }
}
