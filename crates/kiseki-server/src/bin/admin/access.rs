//! `kiseki-admin access`: a cluster admin asks to see what is a tenant's, and the tenant's admin
//! approves or denies it (`I-T4`). The certificate says who asks and who answers.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::access_request::Scope;
use pb::control_service_client::ControlServiceClient as Client;
use serde_json::json;
use uuid::Uuid;

use super::records_read::{quoted, shown as time};
use super::tenant::tenant_id;
use super::{on_control_leader, ServerFlags, ServerTarget};

const TAKES: &str = "access takes `request <tenant-id> [--namespace ID] [--hours N]`, \
                     `approve <id>`, `deny <id> [--reason TEXT]` or `list`";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Request {
        tenant: Uuid,
        /// Only this one of its namespaces.
        namespace: Option<Uuid>,
        /// 0: as many as the server gives who says nothing.
        hours: u32,
    },
    Approve(String),
    Deny {
        id: String,
        reason: String,
    },
    List,
}

/// The words after `access`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::control();
    let (mut words, mut options) = (Vec::new(), std::collections::BTreeMap::new());
    let mut i = 0;
    while i < rest.len() {
        let word = rest[i].as_str();
        let value = match word {
            "--namespace" | "--hours" | "--reason" => Some(super::flag_value(rest, &mut i)?),
            _ if !word.starts_with("--") => {
                words.push(word);
                None
            }
            _ if flags.take(rest, &mut i)? => None,
            _ => return Err(format!("unknown access option: {word}; {TAKES}")),
        };
        if value.is_some_and(|value| options.insert(word, value).is_some()) {
            return Err(format!("{word} is there twice"));
        }
        i += 1;
    }
    let step = match words[..] {
        ["request", tenant] => {
            let namespace = options.remove("--namespace").map(|id| {
                id.parse()
                    .map_err(|_| format!("`{id}` is no namespace's id, which is a UUID"))
            });
            let hours = options.remove("--hours").map(|hours| {
                let hours = hours.parse().ok().filter(|hours| *hours > 0);
                hours.ok_or("--hours takes a number from 1")
            });
            Step::Request {
                tenant: tenant_id(tenant)?,
                namespace: namespace.transpose()?,
                hours: hours.transpose()?.unwrap_or_default(),
            }
        }
        ["approve", id] => Step::Approve(id.to_owned()),
        ["deny", id] => Step::Deny {
            id: id.to_owned(),
            reason: options.remove("--reason").unwrap_or_default(),
        },
        ["list"] => Step::List,
        _ => return Err(TAKES.into()),
    };
    if let Some(left) = options.keys().next() {
        return Err(format!("{left} does not go with `{}`; {TAKES}", words[0]));
    }
    Ok((step, flags.target("access")?))
}

fn state_of(request: &pb::KnownAccessRequest) -> &'static str {
    use pb::AccessState as State;
    match State::try_from(request.state) {
        Ok(State::Pending) => "waits for the tenant's admin",
        Ok(State::Approved) => "approved",
        Ok(State::Denied) => "denied",
        Ok(State::Expired) => "over",
        Ok(State::Unspecified) | Err(_) => "unknown",
    }
}

fn level_of(request: &pb::KnownAccessRequest) -> &'static str {
    match request.access_level() {
        pb::AccessLevel::ReadWrite => "read-write",
        pb::AccessLevel::ReadOnly => "read-only",
        pb::AccessLevel::Unspecified => "unknown",
    }
}

fn listed(all: &[pb::KnownAccessRequest], is_json: bool) -> String {
    let tenant = |r: &pb::KnownAccessRequest| r.tenant_id.clone().unwrap_or_default().value;
    if is_json {
        let all: Vec<_> = all
            .iter()
            .map(|r| {
                json!({
                    "request_id": r.request_id,
                    "requester": r.requester,
                    "tenant_id": tenant(r),
                    "only_namespace": r.only_namespace,
                    "access_level": level_of(r),
                    "duration_hours": r.duration_hours,
                    "requested_ms": r.requested_ms,
                    "until_ms": r.until_ms,
                    "state": state_of(r),
                })
            })
            .collect();
        return format!("{}\n", json!({ "access_requests": all }));
    }
    if all.is_empty() {
        return "no access requests\n".into();
    }
    let mut out = String::new();
    for r in all {
        let of = if r.only_namespace.is_empty() {
            "all of it".to_owned()
        } else {
            format!("only namespace {}", quoted(&r.only_namespace))
        };
        let until = match r.until_ms {
            0 => String::new(),
            ms => format!(", until {}", time(ms)),
        };
        let _ = writeln!(
            out,
            "{}  {}{until}\n  tenant {}, {of}, {} for {} h\n  asked by {} at {}",
            r.request_id,
            state_of(r),
            tenant(r),
            level_of(r),
            r.duration_hours,
            quoted(&r.requester),
            time(r.requested_ms),
        );
    }
    out
}

/// What is asked for. To read only: an approval opens nothing that writes.
fn ask_for(tenant: Uuid, namespace: Option<Uuid>, hours: u32) -> pb::AccessRequest {
    let value = tenant.to_string();
    pb::AccessRequest {
        tenant_id: Some(pb::OrgId { value }),
        scope: namespace.map(|id| {
            let value = id.to_string();
            Scope::Namespace(pb::NamespaceId { value })
        }),
        duration_hours: hours,
        access_level: pb::AccessLevel::ReadOnly.into(),
        // The certificate says it.
        requester: String::new(),
    }
}

/// Do it, as the admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, is_json: bool) -> Result<String, String> {
    match step {
        Step::Request {
            tenant,
            namespace,
            hours,
        } => on_control_leader(control, |channel| async move {
            let ask = ask_for(*tenant, *namespace, *hours);
            let asked = Client::new(channel).request_access(ask).await?;
            let id = asked.into_inner().request_id;
            Ok(if is_json {
                format!("{}\n", json!({ "request_id": id }))
            } else {
                format!(
                    "access request {id}\nit waits for an admin of tenant {tenant}: \
                     `kiseki-admin access approve {id}`\n"
                )
            })
        }),
        Step::Approve(id) => on_control_leader(control, |channel| async move {
            let ask = pb::ApproveAccessRequest {
                request_id: id.clone(),
                ..Default::default()
            };
            Client::new(channel).approve_access(ask).await?;
            Ok(answered(id, "approved", is_json))
        }),
        Step::Deny { id, reason } => on_control_leader(control, |channel| async move {
            let ask = pb::DenyAccessRequest {
                request_id: id.clone(),
                reason: reason.clone(),
                ..Default::default()
            };
            Client::new(channel).deny_access(ask).await?;
            Ok(answered(id, "denied", is_json))
        }),
        Step::List => on_control_leader(control, |channel| async move {
            let ask = pb::ListAccessRequestsRequest {};
            let got = Client::new(channel).list_access_requests(ask).await?;
            Ok(listed(&got.into_inner().requests, is_json))
        }),
    }
}

fn answered(id: &str, how: &str, is_json: bool) -> String {
    if is_json {
        format!("{}\n", json!({ "request_id": id, "state": how }))
    } else {
        format!("{how} access request {}\n", quoted(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0b9d3f0c-7a0f-4b39-93b5-0d6d2f1a4c11";

    fn asked(words: &[&str]) -> Result<Step, String> {
        let nodes = ["--control", "h:1,h:2", "--no-tls"];
        let all = words.iter().chain(&nodes).map(|w| (*w).to_owned());
        parse(&all.collect::<Vec<_>>()).map(|(step, _)| step)
    }

    #[test]
    fn the_words_say_what_is_asked() {
        let id = Uuid::parse_str(ID).unwrap();
        let request = |namespace, hours| Step::Request {
            tenant: id,
            namespace,
            hours,
        };
        let upper = ID.to_uppercase();
        let deny = |reason: &str| Step::Deny {
            id: "r".into(),
            reason: reason.into(),
        };
        for (words, want) in [
            (&["request", ID][..], request(None, 0)),
            (
                &["request", ID, "--namespace", &upper, "--hours", "2"],
                request(Some(id), 2),
            ),
            (&["approve", "r"], Step::Approve("r".into())),
            (&["deny", "r"], deny("")),
            (&["deny", "r", "--reason", "no need"], deny("no need")),
            (&["list"], Step::List),
        ] {
            assert_eq!(asked(words), Ok(want), "{words:?}");
        }
    }

    /// An option that would be ignored is refused: whoever writes it counts on it.
    #[test]
    fn what_would_be_ignored_is_refused() {
        for wrong in [
            &[][..],
            &["request"],
            &["request", "physics"],
            &["request", ID, "--namespace", "trials"],
            &["request", ID, "--hours", "0"],
            &["request", ID, "--hours", "1", "--hours", "2"],
            &["request", ID, "--reason", "r"],
            &["approve"],
            &["approve", "r", "--hours", "1"],
            &["request", ID, "--read-write"],
            &["deny", "r", "s"],
            &["list", "--namespace", ID],
            &["list", "--all"],
            &["revoke", "r"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn what_is_asked_for_is_to_read_what_was_named() {
        let id = Uuid::parse_str(ID).unwrap();
        let all = ask_for(id, None, 3);
        assert_eq!(all.access_level(), pb::AccessLevel::ReadOnly);
        assert_eq!(all.tenant_id.unwrap().value, ID);
        assert_eq!((all.duration_hours, all.scope), (3, None));
        let value = ID.to_owned();
        assert_eq!(
            ask_for(id, Some(id), 1).scope,
            Some(Scope::Namespace(pb::NamespaceId { value }))
        );
    }

    #[test]
    fn a_request_is_shown_with_all_that_it_allows() {
        let one = pb::KnownAccessRequest {
            request_id: "r".into(),
            requester: "CN=alice\nCN=bob".into(),
            tenant_id: Some(pb::OrgId { value: ID.into() }),
            only_namespace: "trials".into(),
            access_level: pb::AccessLevel::ReadWrite.into(),
            duration_hours: 2,
            requested_ms: 0,
            until_ms: 7_200_000,
            state: pb::AccessState::Approved.into(),
        };
        let text = listed(std::slice::from_ref(&one), false);
        let want = format!(
            "r  approved, until 1970-01-01T02:00:00.000Z\n  tenant {ID}, only namespace \
             \"trials\", read-write for 2 h\n  asked by \"CN=alice\\nCN=bob\" at \
             1970-01-01T00:00:00.000Z\n"
        );
        assert_eq!(text, want);
        let told: serde_json::Value =
            serde_json::from_str(&listed(std::slice::from_ref(&one), true)).unwrap();
        assert_eq!(told["access_requests"][0]["state"], "approved");
        assert_eq!(told["access_requests"][0]["until_ms"], 7_200_000);
        let waits = pb::KnownAccessRequest {
            only_namespace: String::new(),
            until_ms: 0,
            state: pb::AccessState::Pending.into(),
            ..one
        };
        let text = listed(&[waits], false);
        assert!(
            text.starts_with("r  waits for the tenant's admin\n"),
            "{text}"
        );
        assert!(text.contains(", all of it, "), "{text}");
        assert_eq!(listed(&[], false), "no access requests\n");
    }
}
