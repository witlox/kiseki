//! `kiseki-admin quota`: how much a tenant and its buckets may take (`I-T2`, ADR-025). A cluster
//! admin sets the ceiling of a tenant, and the tenant's admin what it and its buckets may take
//! below that.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::set_quota_request::Scope;

use super::{namespace_of, on_control_leader, ServerFlags, ServerTarget};

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// What the tenant whose admin asks may take and takes, in all or in one bucket.
    Usage(Option<String>),
    /// The ceilings of all tenants.
    Ceilings,
    Set(Whose, pb::Quota),
}

/// Whose limits.
#[derive(Clone, Debug, PartialEq)]
pub enum Whose {
    /// Of the tenant whose admin asks.
    Own,
    Bucket(String),
    /// For a cluster admin.
    Tenant(String),
}

const TAKES: &str = "quota takes `show [<bucket>]`, `show --cluster`, \
     `set [bucket <bucket>|tenant <id>] <name>=<number>|<name>=none …` or \
     `clear [bucket <bucket>|tenant <id>]`; the names are capacity, data-ops and metadata-ops";

/// `10`, `5GiB`, `2T`: in bytes, a unit is 1024 of the one before.
pub(super) fn bytes(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = &text[digits.len()..];
    let unit = unit.strip_suffix("iB").unwrap_or(unit);
    let shift = match unit {
        "" if digits.len() == text.len() => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        "P" => 50,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// `name=number` for each limit that is set.
fn limits(words: &[&str]) -> Result<pb::Quota, String> {
    let mut quota = pb::Quota::default();
    if words.is_empty() {
        return Err(TAKES.into());
    }
    for word in words {
        let (name, to) = word.split_once('=').ok_or(TAKES)?;
        let to = match (name, to) {
            (_, "none") => 0,
            ("capacity", to) => bytes(to).unwrap_or(0),
            (_, to) => to.parse().unwrap_or(0),
        };
        // 0 is likelier a mistake than a way to say `none`.
        if to == 0 && !word.ends_with("=none") {
            return Err(format!("`{word}`: not a number above 0; {TAKES}"));
        }
        let limit = match name {
            "capacity" => &mut quota.capacity_bytes,
            "data-ops" => &mut quota.iops,
            "metadata-ops" => &mut quota.metadata_ops_per_sec,
            _ => return Err(format!("no limit is called `{name}`; {TAKES}")),
        };
        if limit.replace(to).is_some() {
            return Err(format!("`{name}` is there twice"));
        }
    }
    Ok(quota)
}

/// The words after `quota`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut cluster = false;
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--cluster" {
            cluster = true;
        } else if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown quota option: {}", rest[i]));
        }
        i += 1;
    }
    let whose = |words: &[&str]| match words {
        ["bucket", bucket, ..] => (Whose::Bucket((*bucket).to_owned()), 2),
        ["tenant", tenant, ..] => (Whose::Tenant((*tenant).to_owned()), 2),
        _ => (Whose::Own, 0),
    };
    let step = match (cluster, &words[..]) {
        (false, ["show"]) => Step::Usage(None),
        (false, ["show", bucket]) => Step::Usage(Some((*bucket).to_owned())),
        (true, ["show"]) => Step::Ceilings,
        (false, ["set", rest @ ..]) => {
            let (whose, used) = whose(rest);
            Step::Set(whose, limits(&rest[used..])?)
        }
        (false, ["clear", rest @ ..]) => {
            let (whose, used) = whose(rest);
            if rest.len() > used {
                return Err(TAKES.into());
            }
            // A bucket has only the first.
            let ops = (whose == Whose::Own || matches!(whose, Whose::Tenant(_))).then_some(0);
            let none = pb::Quota {
                capacity_bytes: Some(0),
                iops: ops,
                metadata_ops_per_sec: ops,
            };
            Step::Set(whose, none)
        }
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("quota")?))
}

fn limit(of: Option<u64>) -> String {
    match of.unwrap_or(0) {
        0 => "none".into(),
        limit => limit.to_string(),
    }
}

fn three(of: &pb::Quota) -> String {
    format!(
        "capacity {}, data-ops {}, metadata-ops {}",
        limit(of.capacity_bytes),
        limit(of.iops),
        limit(of.metadata_ops_per_sec)
    )
}

fn three_json(of: &pb::Quota) -> String {
    format!(
        r#"{{"capacity":{},"data_ops":{},"metadata_ops":{}}}"#,
        of.capacity_bytes.unwrap_or(0),
        of.iops.unwrap_or(0),
        of.metadata_ops_per_sec.unwrap_or(0)
    )
}

fn id(of: &pb::NamespaceUsage) -> &str {
    of.namespace_id.as_ref().map_or("", |id| &id.value)
}

/// What counts of one namespace.
fn counts(of: &pb::NamespaceUsage) -> u64 {
    let replaced = if of.held { of.replaced_bytes } else { 0 };
    let there = of.used_bytes.saturating_add(of.uploads_bytes);
    there.saturating_add(replaced)
}

fn usage(mut got: pb::GetTenantUsageResponse, only: Option<&str>, json: bool) -> String {
    let all = got.namespaces.iter().map(counts);
    let used = all.fold(0, u64::saturating_add);
    if let Some(only) = only {
        got.namespaces.retain(|of| id(of) == only);
    }
    let [holds, own, ceiling] = [got.holds, got.own, got.ceiling].map(Option::unwrap_or_default);
    if json {
        let namespaces = got.namespaces.iter().map(|of| {
            format!(
                r#"{{"id":"{}","capacity":{},"used":{},"replaced":{},"held":{},"uploads":{}}}"#,
                id(of),
                of.capacity_bytes,
                of.used_bytes,
                of.replaced_bytes,
                of.held,
                of.uploads_bytes
            )
        });
        let namespaces: Vec<_> = namespaces.collect();
        return format!(
            r#"{{"used":{used},"holds":{},"own":{},"ceiling":{},"namespaces":[{}]}}"#,
            three_json(&holds),
            three_json(&own),
            three_json(&ceiling),
            namespaces.join(",")
        );
    }
    let mut lines = vec![
        format!("used {used} bytes"),
        format!("holds {}", three(&holds)),
        format!("  set by you {}", three(&own)),
        format!("  set by the cluster's admin {}", three(&ceiling)),
    ];
    for of in &got.namespaces {
        let of_it = limit(Some(of.capacity_bytes));
        let used = of.used_bytes;
        let kept = of.replaced_bytes;
        let kept = if of.held {
            format!(", and {kept} replaced that a retention hold keeps")
        } else {
            String::new()
        };
        let uploads = match of.uploads_bytes {
            0 => String::new(),
            bytes => format!(", and {bytes} in uploads that are not complete"),
        };
        let id = id(of);
        lines.push(format!(
            "namespace {id} used {used} capacity {of_it}{kept}{uploads}"
        ));
    }
    lines.join("\n") + "\n"
}

fn ceilings(got: &pb::ListQuotaCeilingsResponse, json: bool) -> String {
    let each = got.ceilings.iter().map(|of| {
        let tenant = of.org_id.as_ref().map_or("", |id| &id.value);
        let quota = of.quota.unwrap_or_default();
        if json {
            format!(
                r#"{{"tenant":"{tenant}","ceiling":{}}}"#,
                three_json(&quota)
            )
        } else {
            format!("tenant {tenant} {}\n", three(&quota))
        }
    });
    let each: Vec<_> = each.collect();
    if json {
        format!("[{}]", each.join(","))
    } else if each.is_empty() {
        "no tenant has a ceiling\n".into()
    } else {
        each.concat()
    }
}

/// Show or set it, as the admin whose certificate this is.
pub fn run(step: Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Usage(bucket) => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::GetTenantUsageRequest {};
                let got = Client::new(channel).get_tenant_usage(ask).await?;
                Ok(got.into_inner())
            })?;
            let only = bucket.map(|bucket| namespace_of(&bucket).value);
            Ok(usage(got, only.as_deref(), json))
        }
        Step::Ceilings => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::ListQuotaCeilingsRequest {};
                let got = Client::new(channel).list_quota_ceilings(ask).await?;
                Ok(got.into_inner())
            })?;
            Ok(ceilings(&got, json))
        }
        Step::Set(whose, quota) => {
            let scope = match whose {
                Whose::Own => None,
                Whose::Bucket(bucket) => Some(Scope::NamespaceId(namespace_of(&bucket))),
                Whose::Tenant(value) => Some(Scope::OrgId(pb::OrgId { value })),
            };
            let ask = pb::SetQuotaRequest {
                scope,
                quota: Some(quota),
            };
            on_control_leader(control, |channel| {
                let ask = ask.clone();
                async move {
                    Client::new(channel).set_quota(ask).await?;
                    Ok(())
                }
            })?;
            Ok(if json {
                r#"{"set":true}"#.into()
            } else {
                "set; what is there stays, and what is over it can only shrink\n".into()
            })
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

    fn quota(capacity: Option<u64>, data: Option<u64>, metadata: Option<u64>) -> pb::Quota {
        pb::Quota {
            capacity_bytes: capacity,
            iops: data,
            metadata_ops_per_sec: metadata,
        }
    }

    #[test]
    fn the_words_say_what_to_do() {
        let bucket = || Whose::Bucket("b".into());
        let tenant = || Whose::Tenant("t".into());
        for (words, step) in [
            (&["show"][..], Step::Usage(None)),
            (&["show", "b"], Step::Usage(Some("b".into()))),
            (&["show", "--cluster"], Step::Ceilings),
            (
                &["set", "capacity=5GiB"],
                Step::Set(Whose::Own, quota(Some(5 << 30), None, None)),
            ),
            (
                &["set", "bucket", "b", "capacity=7"],
                Step::Set(bucket(), quota(Some(7), None, None)),
            ),
            (
                &["set", "tenant", "t", "data-ops=9", "metadata-ops=none"],
                Step::Set(tenant(), quota(None, Some(9), Some(0))),
            ),
            (
                &["clear", "tenant", "t"],
                Step::Set(tenant(), quota(Some(0), Some(0), Some(0))),
            ),
            (
                &["clear", "bucket", "b"],
                Step::Set(bucket(), quota(Some(0), None, None)),
            ),
        ] {
            assert_eq!(asked(words), Ok(step), "{words:?}");
        }
        for wrong in [
            &[][..],
            &["set"],
            &["set", "bucket", "b"],
            &["set", "capacity"],
            &["set", "capacity=0"],
            &["set", "capacity=5GB"],
            &["set", "capacity=99999999P"],
            &["set", "capacity=1", "capacity=2"],
            &["set", "speed=1"],
            &["clear", "capacity"],
            &["set", "--cluster", "capacity=1"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn units_are_1024_of_the_one_before() {
        for (text, is) in [
            ("10", Some(10)),
            ("3K", Some(3072)),
            ("2MiB", Some(2 << 20)),
            ("1T", Some(1 << 40)),
            ("1PiB", Some(1 << 50)),
            ("1B", None),
            ("iB", None),
            ("", None),
            ("-1", None),
            ("1.5G", None),
        ] {
            assert_eq!(bytes(text), is, "{text}");
        }
    }

    #[test]
    fn what_is_used_is_told_with_what_a_hold_keeps() {
        let ns = |value: &str, held| pb::NamespaceUsage {
            namespace_id: Some(pb::NamespaceId {
                value: value.into(),
            }),
            capacity_bytes: 9,
            used_bytes: 5,
            replaced_bytes: 2,
            held,
            uploads_bytes: 0,
        };
        let got = || pb::GetTenantUsageResponse {
            ceiling: Some(quota(Some(100), None, None)),
            own: Some(quota(Some(0), None, None)),
            holds: Some(quota(Some(100), None, None)),
            namespaces: vec![ns("a", false), ns("b", true)],
        };
        let text = usage(got(), None, false);
        assert!(text.starts_with("used 12 bytes\nholds capacity 100, data-ops none"));
        assert!(text.contains("set by you capacity none"), "{text}");
        assert!(text.contains("namespace a used 5 capacity 9\n"), "{text}");
        assert!(text.contains("and 2 replaced that a retention hold keeps"));
        let one = usage(got(), Some("a"), true);
        let one: serde_json::Value = serde_json::from_str(&one).unwrap();
        assert_eq!(one["used"], 12, "of all");
        assert_eq!(one["namespaces"].as_array().unwrap().len(), 1);
        assert_eq!(one["ceiling"]["capacity"], 100);
    }

    #[test]
    fn ceilings_are_told_by_tenant() {
        let mut got = pb::ListQuotaCeilingsResponse::default();
        assert_eq!(ceilings(&got, false), "no tenant has a ceiling\n");
        got.ceilings.push(pb::QuotaCeiling {
            org_id: Some(pb::OrgId { value: "t".into() }),
            quota: Some(quota(Some(4), None, None)),
        });
        assert!(ceilings(&got, false).starts_with("tenant t capacity 4, data-ops none"));
        let json: serde_json::Value = serde_json::from_str(&ceilings(&got, true)).unwrap();
        assert_eq!(json[0]["ceiling"]["capacity"], 4);
    }
}
