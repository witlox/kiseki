//! Rights lists as text (ADR-059 D8), as `kiseki-admin rights` and `kiseki-client rights`
//! show and read them. One line is one entry:
//!
//! ```text
//! change 1b4e28ba-2fa1-11d2-883f-0016d3cca427
//! deny group:https://idp.example#interns delete this,files,directories
//! allow every read,list,pass this,files,directories
//! ```

use kiseki_proto::v1 as pb;
use pb::rights_entry::Who;

use crate::grpc::rights::LIST_VERSION;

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
pub const NOBODY: &str = "nobody";

/// Above the entries of a tenant's two lists.
pub const MAKES: &str = "who-makes-buckets:";
/// Above the entries that a new bucket gets.
pub const NEW: &str = "new-bucket:";

/// What an admin has to know who denies a group something (ADR-059 D3, step 9).
pub const TICKETS: &str = "What is denied to a group is denied to everybody who comes with a \
                           Kerberos ticket too: a ticket does not say who is in it.";

/// [`TICKETS`] and a line end, if an entry of `list` denies a group something.
#[must_use]
pub fn note_of_groups(list: Option<&pb::RightsList>) -> String {
    let denies = |e: &pb::RightsEntry| {
        e.effect() == pb::RightsEffect::Deny && matches!(e.who, Some(Who::Group(_)))
    };
    let any = list.is_some_and(|list| list.entries.iter().any(denies));
    if any {
        format!("{TICKETS}\n")
    } else {
        String::new()
    }
}

/// Whether a terminal would obey this or not show it: control characters, those that turn the
/// direction of what follows, and those without a width.
#[must_use]
pub fn is_hidden(c: char) -> bool {
    let formats = matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}');
    c.is_control() || formats
}

/// A name without white space, so that a line falls apart in one way only, and without
/// anything that a terminal would obey.
#[must_use]
pub fn escaped(name: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for c in name.chars() {
        if c == '%' || c.is_whitespace() || is_hidden(c) {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                let _ = write!(out, "%{byte:02X}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The name that [`escaped`] made this of. `None` if it can be of none.
#[must_use]
pub fn unescaped(name: &str) -> Option<String> {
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

/// `ISSUER#NAME`, as an entry has it.
#[must_use]
pub fn named(text: &str) -> Option<pb::NamedByIssuer> {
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
        // It is of this group, which has no right to it.
        "none" => Vec::new(),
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
    let rights = if rights.is_empty() {
        "none".to_owned()
    } else if rights.len() == RIGHTS.len() {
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

/// The entries of a list.
///
/// # Errors
/// The list has something that this version does not know.
pub fn lines(list: Option<&pb::RightsList>) -> Result<Vec<String>, String> {
    let Some(list) = list else {
        return Ok(Vec::new());
    };
    if list.version != LIST_VERSION {
        return Err("the list is of a version that this tool does not know".into());
    }
    list.entries.iter().map(line).collect()
}

/// The entries as a file has them.
#[must_use]
pub fn block(lines: &[String]) -> String {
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
pub struct Asked {
    /// The change that it was made from. Empty: there was none.
    pub replaces: String,
    /// The entries under each heading, if there are any or it says [`NOBODY`]. A
    /// bucket's are under none.
    pub lists: Vec<(String, Option<Vec<pb::RightsEntry>>)>,
}

/// What `text` says.
///
/// # Errors
/// Which line cannot be read, and why.
pub fn read(text: &str) -> Result<Asked, String> {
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

/// The one list that a file has for a bucket, a directory or a file, and the change that
/// it was made from.
///
/// # Errors
/// There is none, or another one too.
pub fn bucket_list(asked: Asked) -> Result<(pb::RightsList, String), String> {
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

/// The two lists that a file has for a tenant, and the change that they were made from.
///
/// # Errors
/// One is missing, or there is something else.
pub fn tenant_lists(mut asked: Asked) -> Result<(pb::TenantRights, String), String> {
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
