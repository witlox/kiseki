//! `kiseki-admin retention-hold`: keep a bucket's or a tenant's data on the
//! disks, whatever is deleted (I-C2b, ADR-010), for a cluster admin.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::set_retention_hold_request::Scope;

use super::records_read::{quoted, shown as time};
use super::{json_escape, namespace_of, on_control_leader, ServerFlags, ServerTarget};

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Set {
        id: String,
        on: Scope,
        reason: String,
    },
    Release(String),
    List,
}

const TAKES: &str = "retention-hold takes `set <hold-id> bucket <bucket>|tenant <tenant-id> \
                     --reason TEXT`, `release <hold-id>` or `list`";

/// The words after `retention-hold`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let (mut words, mut reason) = (Vec::new(), None);
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--reason" {
            i += 1;
            reason = rest.get(i).filter(|r| !r.trim().is_empty()).cloned();
            if reason.is_none() {
                return Err("--reason needs a text".into());
            }
        } else if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown retention-hold option: {}", rest[i]));
        }
        i += 1;
    }
    let step = match (&words[..], reason) {
        (["set", id, what, on], Some(reason)) => {
            let on = match *what {
                "bucket" => Scope::NamespaceId(namespace_of(on)),
                "tenant" => Scope::OrgId(pb::OrgId {
                    value: (*on).to_owned(),
                }),
                _ => return Err(TAKES.into()),
            };
            let id = (*id).to_owned();
            Step::Set { id, on, reason }
        }
        (["release", id], None) => Step::Release((*id).to_owned()),
        (["list"], None) => Step::List,
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("retention-hold")?))
}

fn listed(all: &[pb::KnownRetentionHold], is_json: bool) -> String {
    use pb::known_retention_hold::Scope as On;
    if is_json {
        let all: Vec<_> = all
            .iter()
            .map(|hold| {
                let (tenant, namespace) = match &hold.scope {
                    Some(On::OrgId(id)) => (Some(&id.value), None),
                    Some(On::Namespace(named)) => (None, Some(named)),
                    None => (None, None),
                };
                // Nobody set one that a tag makes, so nobody releases it.
                let set_by = if hold.hold_id.is_empty() {
                    "hipaa-tag"
                } else {
                    "admin"
                };
                serde_json::json!({
                    "hold_id": hold.hold_id,
                    "tenant_id": tenant,
                    "namespace": namespace,
                    "set_by": set_by,
                    "set_ms": hold.set_ms,
                })
            })
            .collect();
        return format!("{}\n", serde_json::json!({ "retention_holds": all }));
    }
    if all.is_empty() {
        return "no retention holds\n".into();
    }
    let line = |hold: &pb::KnownRetentionHold| {
        let on = match &hold.scope {
            Some(On::OrgId(id)) => format!("tenant {}", id.value),
            Some(On::Namespace(named)) => format!("namespace {}", quoted(named)),
            None => "unknown".into(),
        };
        if hold.hold_id.is_empty() {
            format!("{on}: by its HIPAA tag, each object for six years after its end\n")
        } else {
            let (id, since) = (quoted(&hold.hold_id), time(hold.set_ms));
            format!("{on}: hold {id}, set by an admin at {since}\n")
        }
    };
    all.iter().map(line).collect()
}

/// Set, release or list them, as the cluster admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    let (id, done) = match step {
        Step::List => {
            return on_control_leader(control, |channel| async move {
                let ask = pb::ListRetentionHoldsRequest {};
                let got = Client::new(channel).list_retention_holds(ask).await?;
                Ok(listed(&got.into_inner().holds, json))
            })
        }
        Step::Set { id, on, reason } => {
            on_control_leader(control, |channel| async move {
                let ask = pb::SetRetentionHoldRequest {
                    hold_id: id.clone(),
                    scope: Some(on.clone()),
                    // It lasts until it is released, whatever is said here.
                    ttl_seconds: 0,
                    reason: reason.clone(),
                };
                Client::new(channel).set_retention_hold(ask).await
            })?;
            (id, "set")
        }
        Step::Release(id) => {
            on_control_leader(control, |channel| async move {
                let hold_id = id.clone();
                let ask = pb::ReleaseRetentionHoldRequest { hold_id };
                Client::new(channel).release_retention_hold(ask).await
            })?;
            (id, "released")
        }
    };
    Ok(if json {
        format!(r#"{{"hold_id":"{}","{done}":true}}"#, json_escape(id))
    } else {
        format!("{done} retention hold {id}\n")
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
    fn the_words_say_what_is_held() {
        let set = |on| {
            Ok(Step::Set {
                id: "h".into(),
                on,
                reason: "audit".into(),
            })
        };
        let id = "0b9d3f0c-7a0f-4b39-93b5-0d6d2f1a4c11";
        let bucket = asked(&["set", "h", "bucket", id, "--reason", "audit"]);
        assert_eq!(
            bucket,
            set(Scope::NamespaceId(pb::NamespaceId { value: id.into() }))
        );
        let tenant = asked(&["set", "h", "tenant", id, "--reason", "audit"]);
        assert_eq!(tenant, set(Scope::OrgId(pb::OrgId { value: id.into() })));
        assert_eq!(asked(&["release", "h"]), Ok(Step::Release("h".into())));
        assert_eq!(asked(&["list"]), Ok(Step::List));
        for wrong in [
            &["set", "h", "bucket", "b"][..],
            &["set", "h", "bucket", "b", "--reason", " "],
            &["set", "h", "pool", "b", "--reason", "r"],
            &["set", "h", "--reason", "r"],
            &["release"],
            &["list", "h"],
            &["list", "--reason", "r"],
            &[],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    /// Whoever wants to delete something sees whether an admin has to release a hold, or whether
    /// no one can.
    #[test]
    fn a_hold_is_shown_with_who_made_it() {
        use pb::known_retention_hold::Scope as On;
        let id = "0b9d3f0c-7a0f-4b39-93b5-0d6d2f1a4c11";
        let all = [
            pb::KnownRetentionHold {
                hold_id: "a\nb".into(),
                scope: Some(On::Namespace("trials".into())),
                set_ms: 1000,
            },
            pb::KnownRetentionHold {
                hold_id: String::new(),
                scope: Some(On::OrgId(pb::OrgId { value: id.into() })),
                set_ms: 0,
            },
        ];
        let want = format!(
            "namespace \"trials\": hold \"a\\nb\", set by an admin at \
             1970-01-01T00:00:01.000Z\ntenant {id}: by its HIPAA tag, each object for six years after its end\n"
        );
        assert_eq!(listed(&all, false), want);
        let told: serde_json::Value = serde_json::from_str(&listed(&all, true)).unwrap();
        let told = &told["retention_holds"];
        assert_eq!(told[0]["set_by"], "admin");
        assert_eq!(
            (&told[1]["set_by"], &told[1]["tenant_id"]),
            (&"hipaa-tag".into(), &id.into())
        );
        assert_eq!(listed(&[], false), "no retention holds\n");
    }
}
