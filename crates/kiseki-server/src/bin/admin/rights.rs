//! `kiseki-admin rights`: the rights inside a tenant (ADR-059 D8), for its admin.
//!
//! What `show` prints is what `set` reads. One line is one entry:
//!
//! ```text
//! change 1b4e28ba-2fa1-11d2-883f-0016d3cca427
//! deny group:https://idp.example#interns delete this,files,directories
//! allow every read,list,pass this,files,directories
//! ```

use kiseki_control::grpc::rights::LIST_VERSION;
use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::rights_entry::Who;

use super::{json_escape, namespace_of, on_control_leader, ServerTarget};

/// Whose rights.
#[derive(Debug, PartialEq, Eq)]
pub enum Of {
    /// A namespace's: the bucket's name, or the namespace's id.
    Bucket(String),
    /// The tenant's own settings.
    Tenant,
}

/// What to do with them.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Print them.
    Show,
    /// Put what this file says in their place.
    Set {
        /// `-` is the standard input.
        file: String,
    },
    /// Print the bucket's policy.
    ShowPolicy,
    /// Give the bucket the policy in this file.
    SetPolicy {
        /// As in [`Step::Set`].
        file: String,
    },
    /// Take the bucket's policy away.
    RemovePolicy,
}

const RIGHTS: [(&str, pb::Right); 7] = [
    ("read", pb::Right::Read),
    ("write", pb::Right::Write),
    ("delete", pb::Right::Delete),
    ("list", pb::Right::List),
    ("add", pb::Right::Add),
    ("pass", pb::Right::Pass),
    ("rights", pb::Right::ChangeRights),
];

/// Instead of entries. Without it a list has none by mistake: the file was cut
/// off, or shows that nobody set any.
const NOBODY: &str = "nobody";

/// Above the entries of a tenant's two lists.
const MAKES: &str = "who-makes-buckets:";
const NEW: &str = "new-bucket:";

/// A name without white space, so that a line falls apart in one way only.
fn escaped(name: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for c in name.chars() {
        if c == '%' || c.is_whitespace() || c.is_control() {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                let _ = write!(out, "%{byte:02X}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescaped(name: &str) -> Option<String> {
    let mut parts = name.split('%');
    let mut out = parts.next()?.as_bytes().to_vec();
    for part in parts {
        let (code, rest) = part.split_at_checked(2)?;
        if !code.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        out.push(u8::from_str_radix(code, 16).ok()?);
        out.extend_from_slice(rest.as_bytes());
    }
    String::from_utf8(out).ok()
}

fn named(text: &str) -> Option<pb::NamedByIssuer> {
    let (issuer, name) = text.split_once('#')?;
    let (issuer, name) = (unescaped(issuer)?, unescaped(name)?);
    Some(pb::NamedByIssuer { issuer, name })
}

fn entry(line: &str) -> Result<pb::RightsEntry, String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let [effect, who, rights, places] = words[..] else {
        return Err("takes four words: allow or deny, whom, which rights, of what".into());
    };
    let effect = match effect {
        "allow" => pb::RightsEffect::Allow,
        "deny" => pb::RightsEffect::Deny,
        other => return Err(format!("starts with allow or deny, not {other}")),
    };
    let who = match who.split_once(':') {
        None if who == "every" => Some(Who::Every(true)),
        None if who == "anyone" => Some(Who::Anyone(true)),
        Some(("identity", who)) => named(who).map(Who::Identity),
        Some(("group", who)) => named(who).map(Who::Group),
        _ => None,
    };
    let who = who.ok_or(
        "is for anyone, every, identity:ISSUER#SUBJECT or group:ISSUER#NAME, \
         with %20 for a space and %25 for %",
    )?;
    let right = |word| {
        let known = RIGHTS.iter().find(|(name, _)| *name == word);
        let known = known.map(|(_, right)| i32::from(*right));
        known.ok_or_else(|| format!("names a right that there is not: {word}"))
    };
    let rights = match rights {
        "all" => RIGHTS.iter().map(|(_, right)| (*right).into()).collect(),
        rights => rights.split(',').map(right).collect::<Result<_, _>>()?,
    };
    let mut entry = pb::RightsEntry {
        who: Some(who),
        effect: effect.into(),
        rights,
        ..Default::default()
    };
    for place in places.split(',') {
        match place {
            "this" => entry.itself = true,
            "files" => entry.files = true,
            "directories" => entry.directories = true,
            other => return Err(format!("is of this, files, directories, not {other}")),
        }
    }
    Ok(entry)
}

/// A server that knows more than this tool may say what this one cannot. It is
/// not left out: it could deny, and `set` would drop it.
fn line(entry: &pb::RightsEntry) -> Result<String, String> {
    let unknown = || "the list has an entry that this version does not know".to_owned();
    let named = |kind, who: &pb::NamedByIssuer| {
        let (issuer, name) = (escaped(&who.issuer), escaped(&who.name));
        format!("{kind}:{issuer}#{name}")
    };
    let effect = match entry.effect() {
        pb::RightsEffect::Allow => "allow",
        pb::RightsEffect::Deny => "deny",
        pb::RightsEffect::Unspecified => return Err(unknown()),
    };
    let who = match &entry.who {
        Some(Who::Identity(who)) => named("identity", who),
        Some(Who::Group(who)) => named("group", who),
        Some(Who::Every(_)) => "every".to_owned(),
        Some(Who::Anyone(_)) => "anyone".to_owned(),
        None => return Err(unknown()),
    };
    let name = |right: &i32| {
        let known = RIGHTS.iter().find(|(_, known)| i32::from(*known) == *right);
        known.map(|(name, _)| *name).ok_or_else(unknown)
    };
    let rights: Vec<&str> = entry.rights.iter().map(name).collect::<Result<_, _>>()?;
    let rights = if rights.len() == RIGHTS.len() {
        "all".to_owned()
    } else {
        rights.join(",")
    };
    let places = [
        (entry.itself, "this"),
        (entry.files, "files"),
        (entry.directories, "directories"),
    ];
    let places = places.iter().filter(|(is, _)| *is).map(|(_, name)| *name);
    let places: Vec<&str> = places.collect();
    Ok(format!("{effect} {who} {rights} {}", places.join(",")))
}

fn lines(list: Option<&pb::RightsList>) -> Result<Vec<String>, String> {
    let Some(list) = list else {
        return Ok(Vec::new());
    };
    if list.version != LIST_VERSION {
        return Err("the list is of a version that this tool does not know".into());
    }
    list.entries.iter().map(line).collect()
}

/// The entries as a file has them.
fn block(lines: &[String]) -> String {
    if lines.is_empty() {
        return format!("{NOBODY}\n");
    }
    lines.iter().flat_map(|l| [l, "\n"]).collect()
}

/// Nothing at all is not taken for a list of nobody.
fn list_of(entries: Option<Vec<pb::RightsEntry>>, of: &str) -> Result<pb::RightsList, String> {
    let entries =
        entries.ok_or_else(|| format!("{of} has no entries; if that is meant, say {NOBODY}"))?;
    let version = LIST_VERSION;
    Ok(pb::RightsList { entries, version })
}

/// What a file says.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    /// The change that it was made from. Empty: there was none.
    replaces: String,
    /// The entries under each heading, if there are any or it says [`NOBODY`]. A
    /// bucket's are under none.
    lists: Vec<(String, Option<Vec<pb::RightsEntry>>)>,
}

fn read(text: &str) -> Result<Asked, String> {
    let mut asked = Asked::default();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if let Some(change) = line.strip_prefix("change ") {
            if !std::mem::replace(&mut asked.replaces, change.trim().to_owned()).is_empty() {
                return Err(format!("line {} names a second change", at + 1));
            }
        } else if line == MAKES || line == NEW {
            if asked.lists.iter().any(|(heading, _)| heading == line) {
                return Err(format!("line {} has {line} again", at + 1));
            }
            asked.lists.push((line.to_owned(), None));
        } else {
            if asked.lists.is_empty() {
                asked.lists.push((String::new(), None));
            }
            let Some((_, entries)) = asked.lists.last_mut() else {
                continue;
            };
            if line == NOBODY {
                if entries.replace(Vec::new()).is_some() {
                    return Err(format!("line {} says {NOBODY} after an entry", at + 1));
                }
                continue;
            }
            let entry = entry(line).map_err(|e| format!("line {}: an entry {e}", at + 1))?;
            entries.get_or_insert_with(Vec::new).push(entry);
        }
    }
    Ok(asked)
}

fn bucket_list(asked: Asked) -> Result<(pb::RightsList, String), String> {
    let entries = match <[_; 1]>::try_from(asked.lists) {
        Ok([(heading, entries)]) if heading.is_empty() => entries,
        Err(lists) if lists.is_empty() => None,
        _ => {
            return Err(format!(
                "{MAKES} and {NEW} are the tenant's, not a bucket's"
            ))
        }
    };
    Ok((list_of(entries, "the bucket's list")?, asked.replaces))
}

fn tenant_lists(mut asked: Asked) -> Result<(pb::TenantRights, String), String> {
    let mut take = |heading: &str| {
        let at = asked.lists.iter().position(|(h, _)| h == heading);
        let at = at.ok_or_else(|| format!("{heading} is missing"))?;
        let (_, entries) = asked.lists.remove(at);
        list_of(entries, heading).map(Some)
    };
    let rights = pb::TenantRights {
        who_makes_namespaces: take(MAKES)?,
        new_namespace: take(NEW)?,
    };
    if !asked.lists.is_empty() {
        return Err(format!("every entry is under {MAKES} or {NEW}"));
    }
    Ok((rights, asked.replaces))
}

fn json_list(lines: &[String]) -> String {
    let quoted = lines.iter().map(|l| format!("\"{}\"", json_escape(l)));
    format!("[{}]", quoted.collect::<Vec<_>>().join(","))
}

/// Why it is as it is, for a bucket that nobody set rights for.
fn unset(source: pb::RightsSource) -> &'static str {
    match source {
        pb::RightsSource::Development => {
            "nobody set any: everybody may do everything, since this cluster is for development"
        }
        pb::RightsSource::Nothing => "nobody set any: nobody may do anything",
        pb::RightsSource::Set | pb::RightsSource::Unspecified => "not known",
    }
}

fn shown_bucket(got: &pb::GetNamespaceRightsResponse, json: bool) -> Result<String, String> {
    let (lines, change) = (lines(got.list.as_ref())?, &got.change);
    if json {
        let source = match got.source() {
            pb::RightsSource::Set => "set",
            pb::RightsSource::Development => "development",
            pb::RightsSource::Nothing => "nothing",
            pb::RightsSource::Unspecified => "unknown",
        };
        let (list, change) = (json_list(&lines), json_escape(change));
        return Ok(format!(
            r#"{{"source":"{source}","change":"{change}","list":{list}}}"#
        ));
    }
    if got.list.is_none() {
        return Ok(format!("// {}\n", unset(got.source())));
    }
    Ok(format!("change {change}\n{}", block(&lines)))
}

fn shown_tenant(got: &pb::GetTenantRightsResponse, json: bool) -> Result<String, String> {
    let rights = got.rights.as_ref();
    let makes = lines(rights.and_then(|r| r.who_makes_namespaces.as_ref()))?;
    let new = lines(rights.and_then(|r| r.new_namespace.as_ref()))?;
    let change = &got.change;
    if json {
        let (makes, new, change) = (json_list(&makes), json_list(&new), json_escape(change));
        let set = rights.is_some();
        return Ok(format!(
            r#"{{"set":{set},"change":"{change}","who_makes_buckets":{makes},"new_bucket":{new}}}"#
        ));
    }
    if rights.is_none() {
        return Ok("// nobody made settings for the tenant\n".into());
    }
    let (makes, new) = (block(&makes), block(&new));
    Ok(format!("change {change}\n{MAKES}\n{makes}{NEW}\n{new}"))
}

fn text_of(file: &str) -> Result<String, String> {
    let text = if file == "-" {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(file)
    };
    text.map_err(|e| format!("{file}: {e}"))
}

fn from_file(file: &str) -> Result<Asked, String> {
    read(&text_of(file)?).map_err(|e| format!("{file}: {e}"))
}

/// The policy alone, so that `policy set` reads what `policy show` prints.
fn shown_policy(got: &pb::GetNamespacePolicyResponse, json: bool) -> String {
    match (&got.policy, json) {
        // The server's own JSON.
        (policy, true) => {
            let policy = policy.as_deref().unwrap_or("null");
            let change = json_escape(&got.change);
            format!(r#"{{"change":"{change}","policy":{policy}}}"#)
        }
        (Some(policy), false) => format!("{policy}\n"),
        (None, false) => "// the bucket has no policy\n".into(),
    }
}

fn show_policy(bucket: &str, control: &ServerTarget, json: bool) -> Result<String, String> {
    let got = on_control_leader(control, |channel| async move {
        let mut client = Client::new(channel);
        let ask = pb::GetNamespacePolicyRequest {
            bucket: bucket.to_owned(),
        };
        Ok(client.get_namespace_policy(ask).await?.into_inner())
    })?;
    Ok(shown_policy(&got, json))
}

fn change_policy(
    bucket: &str,
    what: pb::set_namespace_policy_request::What,
    control: &ServerTarget,
    json: bool,
) -> Result<String, String> {
    let ask = &pb::SetNamespacePolicyRequest {
        bucket: bucket.to_owned(),
        what: Some(what),
        replaces: String::new(),
    };
    let set = on_control_leader(control, |channel| async move {
        let mut client = Client::new(channel);
        Ok(client.set_namespace_policy(ask.clone()).await?.into_inner())
    })?;
    let (change, note) = (json_escape(&set.change), json_escape(&set.note));
    Ok(if json {
        format!(r#"{{"change":"{change}","note":"{note}"}}"#)
    } else if set.note.is_empty() {
        format!("set by change {}\n", set.change)
    } else {
        format!("set by change {}\n{}\n", set.change, set.note)
    })
}

/// What a new list is for.
fn of_effect(of: &Of) -> &'static str {
    match of {
        Of::Bucket(_) => {
            "What is made from now on takes its list from this one, and keeps it if you \
             change this one later. What is there already keeps the list that it has.\n"
        }
        Of::Tenant => "",
    }
}

/// Show or set rights of the tenant whose admin's certificate this is.
pub fn run(step: &Step, of: &Of, control: &ServerTarget, json: bool) -> Result<String, String> {
    use pb::set_namespace_policy_request::What;
    let change = match (step, of) {
        (Step::ShowPolicy, Of::Bucket(bucket)) => return show_policy(bucket, control, json),
        (Step::SetPolicy { file }, Of::Bucket(bucket)) => {
            return change_policy(bucket, What::Policy(text_of(file)?), control, json)
        }
        (Step::RemovePolicy, Of::Bucket(bucket)) => {
            return change_policy(bucket, What::Remove(true), control, json)
        }
        (Step::ShowPolicy | Step::SetPolicy { .. } | Step::RemovePolicy, Of::Tenant) => {
            return Err("a policy is a bucket's".into())
        }
        (Step::Show, Of::Bucket(bucket)) => {
            let got = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let ask = pb::GetNamespaceRightsRequest {
                    namespace_id: Some(namespace_of(bucket)),
                };
                Ok(client.get_namespace_rights(ask).await?.into_inner())
            })?;
            return shown_bucket(&got, json);
        }
        (Step::Show, Of::Tenant) => {
            let got = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let ask = pb::GetTenantRightsRequest {};
                Ok(client.get_tenant_rights(ask).await?.into_inner())
            })?;
            return shown_tenant(&got, json);
        }
        (Step::Set { file }, Of::Bucket(bucket)) => {
            let (list, replaces) = bucket_list(from_file(file)?)?;
            let ask = pb::SetNamespaceRightsRequest {
                namespace_id: Some(namespace_of(bucket)),
                list: Some(list),
                replaces,
            };
            let ask = &ask;
            on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let set = client.set_namespace_rights(ask.clone()).await?;
                Ok(set.into_inner().change)
            })?
        }
        (Step::Set { file }, Of::Tenant) => {
            let (rights, replaces) = tenant_lists(from_file(file)?)?;
            let ask = pb::SetTenantRightsRequest {
                rights: Some(rights),
                replaces,
            };
            let ask = &ask;
            on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let set = client.set_tenant_rights(ask.clone()).await?;
                Ok(set.into_inner().change)
            })?
        }
    };
    Ok(if json {
        format!(r#"{{"change":"{}"}}"#, json_escape(&change))
    } else {
        format!("set by change {change}\n{}", of_effect(of))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\
change 1b4e28ba-2fa1-11d2-883f-0016d3cca427
deny group:https://idp.example#the%20interns delete this,files,directories
allow identity:https://idp.example#a%23b#c%25 all this
allow every read,list,pass this,files
allow anyone add directories
";

    /// What is shown can be changed and set again, whatever names are in it.
    #[test]
    fn what_is_shown_is_what_set_reads() {
        let (list, change) = bucket_list(read(LIST).unwrap()).unwrap();
        let name = |at: usize| match &list.entries[at].who {
            Some(Who::Group(who) | Who::Identity(who)) => who.name.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            (name(0).as_str(), name(1).as_str()),
            ("the interns", "a#b#c%")
        );
        let mut got = pb::GetNamespaceRightsResponse {
            list: Some(list),
            change,
            ..Default::default()
        };
        got.set_source(pb::RightsSource::Set);
        let shown = shown_bucket(&got, false).unwrap();
        assert_eq!(shown, LIST.replace("a%23b", "a#b"));
        assert_eq!(read(&shown), read(LIST));

        let text = format!("change c\n{MAKES}\nallow every add this\n{NEW}\n{NOBODY}\n");
        let (rights, change) = tenant_lists(read(&text).unwrap()).unwrap();
        let rights = Some(rights);
        let got = pb::GetTenantRightsResponse { rights, change };
        assert_eq!(shown_tenant(&got, false).unwrap(), text);
    }

    /// "Nobody set any" is not taken for a list of nobody, and neither is a file
    /// that was cut off.
    #[test]
    fn a_bucket_without_rights_says_so() {
        for (source, says) in [
            (pb::RightsSource::Development, "everybody"),
            (pb::RightsSource::Nothing, "nobody may"),
        ] {
            let mut got = pb::GetNamespaceRightsResponse::default();
            got.set_source(source);
            let shown = shown_bucket(&got, false).unwrap();
            assert!(shown.contains(says), "{shown}");
            assert!(bucket_list(read(&shown).unwrap()).is_err());
            // Nor does it stand in the way of a first list.
            let asked = read(&format!("{shown}allow every read this\n")).unwrap();
            let (list, replaces) = bucket_list(asked).unwrap();
            assert_eq!((list.entries.len(), replaces.as_str()), (1, ""));
        }
        for cut in ["", "change c\n"] {
            assert!(bucket_list(read(cut).unwrap()).is_err());
        }
        let nobody = "change c\nnobody\n";
        let (list, change) = bucket_list(read(nobody).unwrap()).unwrap();
        assert_eq!((list.entries.len(), change.as_str()), (0, "c"));
        let mut got = pb::GetNamespaceRightsResponse {
            list: Some(list),
            change,
            ..Default::default()
        };
        assert_eq!(shown_bucket(&got, false).unwrap(), nobody);
        // A list of a later version may have more in it than this tool sees.
        got.list = Some(pb::RightsList {
            version: 2,
            ..Default::default()
        });
        assert!(shown_bucket(&got, false).is_err());
    }

    #[test]
    fn a_line_that_is_not_an_entry_stops_it() {
        for line in [
            "allow every read",
            "allow every read this too",
            "permit every read this",
            "allow everyone read this",
            "allow group:interns read this",
            "allow group:https://idp#a%2 read this",
            "allow group:https://idp#a%+1 read this",
            "allow user:https://idp#a read this",
            "allow every reads this",
            "allow every read,all this",
            "allow every read there",
            "allow every read, this",
        ] {
            assert!(read(line).is_err(), "{line}");
        }
        assert!(read("change a\nchange b\n").is_err());
        assert!(read(&format!("{NEW}\n{NEW}\n")).is_err());
        assert!(read("allow every read this\nnobody\n").is_err());
        let under = format!("{MAKES}\n{NOBODY}\n{NEW}\n{NOBODY}\n");
        assert!(bucket_list(read(&under).unwrap()).is_err());
        assert!(tenant_lists(read(&under).unwrap()).is_ok());
        for text in [
            format!("{NEW}\n{NOBODY}\n"),
            format!("{MAKES}\n{NOBODY}\n"),
            format!("{MAKES}\n{NEW}\n{NOBODY}\n"),
            format!("allow every add this\n{under}"),
        ] {
            assert!(tenant_lists(read(&text).unwrap()).is_err(), "{text}");
        }
    }

    /// `set` would leave out what `show` cannot print.
    #[test]
    fn an_entry_of_a_later_server_is_not_left_out() {
        let good = entry("deny every read this").unwrap();
        for change in [
            (|e| e.who = None) as fn(&mut pb::RightsEntry),
            |e| e.effect = 7,
            |e| e.rights.push(99),
        ] {
            let mut entry = good.clone();
            change(&mut entry);
            let list = Some(pb::RightsList {
                entries: vec![good.clone(), entry],
                version: LIST_VERSION,
            });
            let got = pb::GetNamespaceRightsResponse {
                list,
                ..Default::default()
            };
            assert!(shown_bucket(&got, false).is_err());
            assert!(shown_bucket(&got, true).is_err());
        }
    }
}
