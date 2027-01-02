//! `kiseki-admin tenant`: what the cluster calls its tenants, the compliance tags that a tenant
//! starts with (`I-K9`), and the namespaces of one (ADR-025).

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::ComplianceTag as Tag;
use serde_json::json;
use uuid::Uuid;

use super::{on_control_leader, ServerFlags, ServerTarget, BOLD, RESET};

const TAKES: &str = "tenant takes `list`, `create-org <name> [--tag hipaa|gdpr|revfadp|\
                     swiss-residency]…`, `describe [<tenant-id>]` or `namespaces [<tenant-id> \
                     --access-request <id>]`; a tenant makes its own namespaces, with `bucket make`";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    List,
    Create {
        name: String,
        tags: Vec<Tag>,
    },
    /// Without an id, the tenant whose admin asks.
    Describe(Option<Uuid>),
    Namespaces(Whose),
}

/// Whose namespaces.
#[derive(Clone, Debug, PartialEq)]
pub enum Whose {
    /// Of the tenant whose admin asks.
    Own,
    /// Of another one, with the access request that its admin approved.
    Of(Uuid, String),
}

fn tag_of(word: &str) -> Option<Tag> {
    [Tag::Hipaa, Tag::Gdpr, Tag::Revfadp, Tag::SwissResidency]
        .into_iter()
        .find(|tag| name_of(*tag) == word)
}

const fn name_of(tag: Tag) -> &'static str {
    match tag {
        Tag::Hipaa => "hipaa",
        Tag::Gdpr => "gdpr",
        Tag::Revfadp => "revfadp",
        Tag::SwissResidency => "swiss-residency",
        // One that a version before this could set, by a name of its own.
        Tag::Unspecified => "other",
    }
}

/// As this tool names them. One that a newer server has is another one.
fn names(tags: &[i32]) -> Vec<&'static str> {
    let tag = |tag: &i32| Tag::try_from(*tag).unwrap_or_default();
    tags.iter().map(|t| name_of(tag(t))).collect()
}

/// For a table: something stands in each column.
fn or_none(text: &str) -> &str {
    if text.is_empty() {
        "-"
    } else {
        text
    }
}

pub fn tenant_id(word: &str) -> Result<Uuid, String> {
    word.parse()
        .map_err(|_| format!("`{word}` is no tenant's id, which is a UUID"))
}

/// The words after `tenant`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::control();
    let (mut words, mut tags, mut approval) = (Vec::new(), Vec::new(), None);
    let mut i = 0;
    while i < rest.len() {
        let word = rest[i].as_str();
        if word == "--tag" {
            let tag = super::flag_value(rest, &mut i)?;
            tags.push(tag_of(&tag).ok_or_else(|| format!("`{tag}` is no tag; {TAKES}"))?);
        } else if word == "--access-request" {
            if approval.is_some() {
                return Err("--access-request is there twice".into());
            }
            approval = Some(super::flag_value(rest, &mut i)?);
        } else if !word.starts_with("--") {
            words.push(word);
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown tenant option: {word}; {TAKES}"));
        }
        i += 1;
    }
    let step = match (&words[..], approval) {
        (["create-org", name], None) => Step::Create {
            name: (*name).to_owned(),
            tags,
        },
        _ if !tags.is_empty() => return Err(format!("--tag goes with `create-org`; {TAKES}")),
        (["list"], None) => Step::List,
        (["describe"], None) => Step::Describe(None),
        (["describe", id], None) => Step::Describe(Some(tenant_id(id)?)),
        (["namespaces"], None) => Step::Namespaces(Whose::Own),
        (["namespaces", id], Some(approval)) => {
            Step::Namespaces(Whose::Of(tenant_id(id)?, approval))
        }
        (["namespaces", _], None) => {
            return Err(
                "another tenant's namespaces are seen with its approval: `access request \
                 <tenant-id>`, then `tenant namespaces <tenant-id> --access-request <id>`"
                    .into(),
            )
        }
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.target("tenant")?))
}

fn in_json(one: &pb::Organization) -> serde_json::Value {
    json!({
        "tenant_id": one.org_id.as_ref().map(|id| &id.value),
        "name": one.name,
        "compliance_tags": names(&one.compliance_tags),
    })
}

fn listed(all: &[pb::Organization], is_json: bool) -> String {
    if is_json {
        let all: Vec<_> = all.iter().map(in_json).collect();
        return format!("{}\n", json!({ "organizations": all }));
    }
    if all.is_empty() {
        return "no organizations; a tenant needs none to work\n".into();
    }
    let mut out = format!("{BOLD}{:<36}  {:<28}  NAME{RESET}\n", "TENANT", "TAGS");
    for one in all {
        let id = one.org_id.as_ref().map_or("", |id| id.value.as_str());
        let (tags, name) = (names(&one.compliance_tags).join(","), or_none(&one.name));
        let _ = writeln!(out, "{id:<36}  {:<28}  {name}", or_none(&tags));
    }
    out
}

fn described(one: &pb::Organization, is_json: bool) -> String {
    if is_json {
        return format!("{}\n", in_json(one));
    }
    let id = one.org_id.as_ref().map_or("", |id| id.value.as_str());
    let (tags, name) = (names(&one.compliance_tags).join(", "), or_none(&one.name));
    format!("tenant {id}\nname   {name}\ntags   {}\n", or_none(&tags))
}

fn created(id: &str, tags: &[Tag], is_json: bool) -> String {
    let identity = format!("spiffe://kiseki/tenant/{id}");
    if is_json {
        return format!("{}\n", json!({ "tenant_id": id, "identity": identity }));
    }
    let kept = if tags.is_empty() {
        ""
    } else {
        "its tags apply from now on to all that it has, and cannot be taken back\n"
    };
    format!("created tenant {id}\n{kept}issue certificates for {identity}\n")
}

/// Names are the tenant's: a cluster admin gets none, and is told why.
fn namespaces(all: &[pb::ListedNamespace], is_own: bool, is_json: bool) -> String {
    if is_json {
        let all: Vec<_> = all
            .iter()
            .map(|n| {
                json!({
                    "namespace_id": n.namespace_id.as_ref().map(|id| &id.value),
                    "name": n.name,
                    "shards": n.shards,
                    "compliance_tags": names(&n.compliance_tags),
                    "read_only": n.read_only,
                })
            })
            .collect();
        return format!("{}\n", json!({ "namespaces": all }));
    }
    if all.is_empty() {
        return "no namespaces\n".into();
    }
    let mut out = format!(
        "{BOLD}{:<36}  {:>6}  {:<12}  {:<28}  NAME{RESET}\n",
        "NAMESPACE", "SHARDS", "WRITES", "TAGS"
    );
    for n in all {
        let id = n.namespace_id.as_ref().map_or("", |id| id.value.as_str());
        let writes = if n.read_only { "refused" } else { "taken" };
        let (tags, name) = (names(&n.compliance_tags).join(","), or_none(&n.name));
        let _ = writeln!(
            out,
            "{id:<36}  {:>6}  {writes:<12}  {:<28}  {name}",
            n.shards,
            or_none(&tags)
        );
    }
    if !is_own {
        out.push_str("the names are shown to the tenant's own admin only\n");
    }
    out
}

/// Do it, as the admin whose certificate this is.
pub fn run(step: &Step, control: &ServerTarget, is_json: bool) -> Result<String, String> {
    let org = |id: &Uuid| pb::OrgId {
        value: id.to_string(),
    };
    match step {
        Step::List => on_control_leader(control, |channel| async move {
            let ask = pb::ListOrganizationsRequest {};
            let got = Client::new(channel).list_organizations(ask).await?;
            Ok(listed(&got.into_inner().organizations, is_json))
        }),
        Step::Create { name, tags } => on_control_leader(control, |channel| async move {
            let ask = pb::CreateOrganizationRequest {
                name: name.clone(),
                compliance_tags: tags.iter().map(|tag| i32::from(*tag)).collect(),
                ..Default::default()
            };
            let made = Client::new(channel).create_organization(ask).await?;
            let id = made.into_inner().org_id.unwrap_or_default();
            Ok(created(&id.value, tags, is_json))
        }),
        Step::Describe(tenant) => on_control_leader(control, |channel| async move {
            let org_id = tenant.as_ref().map(org);
            let ask = pb::GetOrganizationRequest { org_id };
            let got = Client::new(channel).get_organization(ask).await?;
            Ok(described(&got.into_inner(), is_json))
        }),
        Step::Namespaces(whose) => {
            let (org_id, approval) = match whose {
                Whose::Own => (None, String::new()),
                Whose::Of(tenant, approval) => (Some(org(tenant)), approval.clone()),
            };
            let (org_id, approval) = (&org_id, &approval);
            let all = on_control_leader(control, |channel| async move {
                let mut there = Client::new(channel);
                let (mut all, mut after) = (Vec::new(), None);
                loop {
                    let ask = pb::ListNamespacesRequest {
                        org_id: org_id.clone(),
                        access_request_id: approval.clone(),
                        after,
                    };
                    let got = there.list_namespaces(ask).await?.into_inner();
                    all.extend(got.namespaces);
                    after = all.last().and_then(|last| last.namespace_id.clone());
                    if !got.more {
                        return Ok(all);
                    }
                }
            })?;
            Ok(namespaces(&all, *whose == Whose::Own, is_json))
        }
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
    fn the_words_say_what_to_do() {
        let id = Uuid::parse_str(ID).unwrap();
        let create = |tags: &[Tag]| Step::Create {
            name: "Physics Dept".into(),
            tags: tags.to_vec(),
        };
        let upper = ID.to_uppercase();
        for (words, want) in [
            (&["list"][..], Step::List),
            (&["create-org", "Physics Dept"], create(&[])),
            (
                &[
                    "create-org",
                    "--tag",
                    "hipaa",
                    "Physics Dept",
                    "--tag",
                    "swiss-residency",
                ],
                create(&[Tag::Hipaa, Tag::SwissResidency]),
            ),
            (&["describe"], Step::Describe(None)),
            (&["describe", &upper], Step::Describe(Some(id))),
            (&["namespaces"], Step::Namespaces(Whose::Own)),
            (
                &["namespaces", ID, "--access-request", "r"],
                Step::Namespaces(Whose::Of(id, "r".into())),
            ),
        ] {
            assert_eq!(asked(words), Ok(want), "{words:?}");
        }
    }

    /// Also each word that there was before: what it made was on one node, and nothing used it.
    #[test]
    fn other_words_are_refused_and_say_what_there_is() {
        for wrong in [
            &[][..],
            &["create-org"],
            &["create-org", "two", "names"],
            &["create-org", "a", "--tag", "hippa"],
            &["create-project", ID, "p"],
            &["create-workload", ID, "w"],
            &["create-namespace", ID, "n"],
            &["delete", ID],
            &["list", "--type", "project"],
            &["list", "--tag", "hipaa"],
        ] {
            let why = asked(wrong).expect_err("refused");
            assert!(why.contains("`bucket make`"), "{wrong:?}: {why}");
        }
        let why = asked(&["namespaces", ID]).expect_err("refused");
        assert!(why.contains("access request"), "{why}");
        for wrong in [
            &["describe", "physics"][..],
            &["namespaces", "physics", "--access-request", "r"],
            &["create-org", "a", "--tag"],
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    fn organization(name: &str, compliance_tags: Vec<i32>) -> pb::Organization {
        pb::Organization {
            org_id: Some(pb::OrgId { value: ID.into() }),
            name: name.into(),
            compliance_tags,
        }
    }

    #[test]
    fn a_tenant_is_shown_with_its_id_name_and_tags() {
        let two = [organization("a b", vec![1, 4]), organization("", vec![0])];
        let table = listed(&two, false);
        assert!(table.contains(&format!("{ID}  hipaa,swiss-residency")));
        assert!(table.contains("  a b\n"), "{table}");
        // It has tags and no record.
        assert!(table.lines().last().unwrap().ends_with("  -"), "{table}");
        assert!(table.lines().last().unwrap().contains("  other "));
        assert!(listed(&[], false).contains("needs none"));
        let told: serde_json::Value = serde_json::from_str(&listed(&two, true)).unwrap();
        let first = json!({
            "tenant_id": ID,
            "name": "a b",
            "compliance_tags": ["hipaa", "swiss-residency"],
        });
        assert_eq!(told["organizations"][0], first);
        let text = described(&two[0], false);
        assert!(text.contains("name   a b\ntags   hipaa, swiss-residency\n"));
    }

    /// `I-K9`: whoever gives a tag is told that it stays.
    #[test]
    fn what_was_made_is_told_with_what_to_do_next() {
        let plain = created(ID, &[], false);
        let next = format!("issue certificates for spiffe://kiseki/tenant/{ID}\n");
        assert!(plain.contains(ID) && plain.ends_with(&next), "{plain}");
        assert!(!plain.contains("taken back"), "{plain}");
        let tagged = created(ID, &[Tag::Hipaa], false);
        assert!(tagged.contains("cannot be taken back"), "{tagged}");
        let told: serde_json::Value = serde_json::from_str(&created(ID, &[], true)).unwrap();
        assert_eq!(told["tenant_id"], ID);
    }

    #[test]
    fn a_namespace_is_shown_with_what_applies_to_it() {
        let one = pb::ListedNamespace {
            namespace_id: Some(pb::NamespaceId { value: ID.into() }),
            shards: 3,
            compliance_tags: vec![2],
            read_only: true,
            name: "trials".into(),
        };
        let own = namespaces(std::slice::from_ref(&one), true, false);
        for told in [ID, " 3 ", "refused", "gdpr", "trials"] {
            assert!(own.contains(told), "{told}: {own}");
        }
        assert!(!own.contains("own admin only"), "{own}");
        let other = pb::ListedNamespace {
            name: String::new(),
            ..one.clone()
        };
        let other = namespaces(&[other], false, false);
        assert!(other.contains("own admin only"), "{other}");
        let told: serde_json::Value =
            serde_json::from_str(&namespaces(&[one], true, true)).unwrap();
        assert_eq!(told["namespaces"][0]["name"], "trials");
        assert_eq!(namespaces(&[], true, false), "no namespaces\n");
    }
}
