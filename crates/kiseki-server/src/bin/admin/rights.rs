//! `kiseki-admin rights`: the rights inside a tenant (ADR-059 D8), for its admin.
//!
//! What `show` prints is what `set` reads. One line is one entry:
//!
//! ```text
//! change 1b4e28ba-2fa1-11d2-883f-0016d3cca427
//! deny group:https://idp.example#interns delete this,files,directories
//! allow every read,list,pass this,files,directories
//! ```

use kiseki_control::rights_text::{
    block, bucket_list, lines, note_of_groups, read, tenant_lists, Asked, MAKES, NEW,
};
use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;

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
    let note;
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
            note = note_of_groups(Some(&list));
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
            let lists = [&rights.who_makes_namespaces, &rights.new_namespace];
            let notes = lists.map(|list| note_of_groups(list.as_ref()));
            note = notes.into_iter().max().unwrap_or_default();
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
        format!("set by change {change}\n{}{note}", of_effect(of))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_control::grpc::rights::LIST_VERSION;
    use kiseki_control::rights_text::NOBODY;
    use pb::rights_entry::Who;

    const LIST: &str = "\
change 1b4e28ba-2fa1-11d2-883f-0016d3cca427
deny group:https://idp.example#the%20interns delete this,files,directories
allow identity:https://idp.example#a%23b#c%25 all this
allow every read,list,pass this,files
allow anyone add directories
";

    #[test]
    fn a_denial_to_a_group_is_told_of() {
        let note = |text: &str| {
            let (list, _) = bucket_list(read(text).unwrap()).unwrap();
            note_of_groups(Some(&list))
        };
        assert!(note(LIST).contains("Kerberos"));
        let others = LIST.replace("deny group:", "allow group:");
        assert_eq!(note(&others), "");
        assert_eq!(note(&LIST.replace("deny group:", "deny identity:")), "");
    }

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
        let (list, _) = bucket_list(read("deny every read this").unwrap()).unwrap();
        let good = list.entries[0].clone();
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
