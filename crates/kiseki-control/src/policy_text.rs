//! A namespace's policy as its admin writes it: an S3 bucket policy (ADR-059 D9).
//!
//! What cannot be judged on every protocol, or is not understood, is refused here and never
//! left out: a condition that nobody asks would make a policy say something else than its
//! author thinks.

use crate::rights_text::TICKETS;
use std::fmt;
use std::marker::PhantomData;

use kiseki_common::rights::{named_fault, Names, Policy, Right, Rights, Statement, Who};
use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, IntoDeserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The longest text, as in AWS.
pub const MAX_BYTES: usize = 20 * 1024;
/// The same with the white space of whoever writes it, or [`write`]: at most about three
/// times as much.
pub const MAX_TEXT: usize = 5 * MAX_BYTES;
/// The most statements.
pub const MAX_STATEMENTS: usize = 100;

const VERSION: &str = "2012-10-17";
/// The version that a policy without one has. It differs in variables, which are refused.
const EARLIER_VERSION: &str = "2008-10-17";
const BUCKETS: &str = "arn:aws:s3:::";
const EVERY: &str = "every";
const EVERYTHING: &str = "*";

/// The first is the one that is written.
const ACTIONS: [(&str, &[Right]); 5] = [
    ("s3:GetObject", &[Right::Read]),
    ("s3:PutObject", &[Right::Add, Right::Write]),
    ("s3:DeleteObject", &[Right::Delete]),
    ("s3:ListBucket", &[Right::List]),
    ("kiseki:ChangeRights", &[Right::ChangeRights]),
];

/// One, or a list. Written by hand, so that a mistake is told where it is.
struct Many<T>(Vec<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Many<T> {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Reads<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Reads<T> {
            type Value = Many<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("one or a list")
            }
            fn visit_str<E: Error>(self, one: &str) -> Result<Many<T>, E> {
                T::deserialize(one.into_deserializer()).map(|one| Many(vec![one]))
            }
            fn visit_map<A: MapAccess<'de>>(self, one: A) -> Result<Many<T>, A::Error> {
                T::deserialize(MapAccessDeserializer::new(one)).map(|one| Many(vec![one]))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut all: A) -> Result<Many<T>, A::Error> {
                let mut many = Vec::new();
                while let Some(one) = all.next_element()? {
                    many.push(one);
                }
                Ok(Many(many))
            }
        }
        from.deserialize_any(Reads(PhantomData))
    }
}

impl<T: Serialize> Serialize for Many<T> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(to),
            all => all.serialize(to),
        }
    }
}

enum Principal {
    /// `"*"`
    Anyone,
    These(Vec<String>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    #[serde(rename = "Kiseki")]
    these: Many<String>,
}

impl<'de> Deserialize<'de> for Principal {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Reads;
        impl<'de> Visitor<'de> for Reads {
            type Value = Principal;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"*\" or {\"Kiseki\": [...]}")
            }
            fn visit_str<E: Error>(self, who: &str) -> Result<Principal, E> {
                if who == EVERYTHING {
                    return Ok(Principal::Anyone);
                }
                Err(E::invalid_value(serde::de::Unexpected::Str(who), &self))
            }
            fn visit_map<A: MapAccess<'de>>(self, named: A) -> Result<Principal, A::Error> {
                let Named { these } = Named::deserialize(MapAccessDeserializer::new(named))?;
                Ok(Principal::These(these.0))
            }
        }
        from.deserialize_any(Reads)
    }
}

impl Serialize for Principal {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Anyone => to.serialize_str(EVERYTHING),
            Self::These(these) => {
                let these = Many(these.clone());
                Named { these }.serialize(to)
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Effect {
    Allow,
    Deny,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct SaidStatement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sid: Option<String>,
    effect: Effect,
    principal: Principal,
    action: Many<String>,
    resource: Many<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct SaidPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    statement: Many<SaidStatement>,
}

fn who(text: &str) -> Result<Who, String> {
    if text == EVERY {
        return Ok(Who::Every);
    }
    let named = |text: &str| {
        let (issuer, name) = text.split_once('#')?;
        Some((issuer.to_owned(), name.to_owned()))
    };
    let who = match text.split_once('/') {
        Some(("identity", text)) => {
            named(text).map(|(issuer, subject)| Who::Identity { issuer, subject })
        }
        Some(("group", text)) => named(text).map(|(issuer, name)| Who::Group { issuer, name }),
        _ => None,
    };
    let who = who.ok_or_else(|| {
        "a principal is \"every\", \"identity/ISSUER#SUBJECT\" or \"group/ISSUER#NAME\"".to_owned()
    })?;
    named_fault(&who).map_or(Ok(who), |fault| Err(fault.to_owned()))
}

fn told_who(who: &Who) -> String {
    match who {
        Who::Identity { issuer, subject } => format!("identity/{issuer}#{subject}"),
        Who::Group { issuer, name } => format!("group/{issuer}#{name}"),
        Who::Every => EVERY.into(),
        // Beside others it says what it says alone.
        Who::Anyone => EVERYTHING.into(),
    }
}

/// The rights of an action, and whether the bucket itself is something to ask it on.
fn action(text: &str) -> Result<Rights, String> {
    if text == EVERYTHING || text.eq_ignore_ascii_case("s3:*") {
        return Ok(Rights::ALL);
    }
    // As in AWS, the case does not matter.
    let known = ACTIONS.iter().find(|(a, _)| a.eq_ignore_ascii_case(text));
    known.map(|(_, rights)| Rights::of(rights)).ok_or_else(|| {
        let known: Vec<_> = ACTIONS.iter().map(|(name, _)| *name).collect();
        let known = known.join(", ");
        format!("the action {text:?} is not known here; there are {known}, s3:* and *")
    })
}

fn told_actions(rights: Rights) -> Vec<String> {
    if rights == Rights::ALL {
        return vec![EVERYTHING.into()];
    }
    let these = ACTIONS.iter().filter(|(_, all)| rights.has(all[0]));
    these.map(|(name, _)| (*name).to_owned()).collect()
}

fn resource(text: &str, bucket: &str) -> Result<Names, String> {
    let other = || format!("the resource {text:?} is not {BUCKETS}{bucket} and nothing in it");
    let inside = text.strip_prefix(BUCKETS).ok_or_else(other)?;
    let inside = inside.strip_prefix(bucket).ok_or_else(other)?;
    if inside.is_empty() {
        return Ok(Names::Namespace);
    }
    let key = inside.strip_prefix('/').ok_or_else(other)?;
    let (key, open) = match key.strip_suffix('*') {
        Some(start) => (start, true),
        None => (key, false),
    };
    if key.is_empty() && !open {
        return Err(format!("the resource {text:?} names no key"));
    }
    if key.contains(['*', '?']) || key.contains("${") {
        return Err(format!(
            "the resource {text:?} has a wildcard before its end, or a variable: \
             only one * at the end is understood"
        ));
    }
    Ok(if open {
        Names::StartingWith(key.to_owned())
    } else {
        Names::Exactly(key.to_owned())
    })
}

fn told_resource(names: &Names, bucket: &str) -> String {
    match names {
        Names::Namespace => format!("{BUCKETS}{bucket}"),
        Names::Exactly(key) => format!("{BUCKETS}{bucket}/{key}"),
        Names::StartingWith(key) => format!("{BUCKETS}{bucket}/{key}*"),
    }
}

fn statement(said: SaidStatement, bucket: &str) -> Result<Statement, String> {
    let who = match said.principal {
        Principal::Anyone => vec![Who::Anyone],
        Principal::These(these) => {
            let these = these.iter().map(|text| who(text));
            these.collect::<Result<_, _>>()?
        }
    };
    let names = said.resource.0.iter().map(|text| resource(text, bucket));
    let names: Vec<Names> = names.collect::<Result<_, _>>()?;
    let mut rights = Rights::default();
    for text in &said.action.0 {
        let these = action(text)?;
        // One that denies would deny nothing.
        if !names.iter().any(|names| names.can_have(these)) {
            return Err(format!(
                "the action {text:?} is not one on the bucket itself, and no key is named"
            ));
        }
        rights = rights.and(these);
    }
    if who.is_empty() || names.is_empty() || rights.is_empty() {
        return Err("it has no principal, no action or no resource".into());
    }
    Ok(Statement {
        label: said.sid,
        who,
        allow: matches!(said.effect, Effect::Allow),
        rights,
        names,
    })
}

/// What somebody who knows AWS does not expect of `policy` (ADR-059 D9). Empty: nothing.
#[must_use]
pub fn note(policy: &Policy) -> String {
    let allows = || policy.statements.iter().filter(|s| s.allow);
    let of_anyone = |s: &Statement| s.who.contains(&Who::Anyone);
    if allows().next().is_none() {
        return "No statement allows anything, so nobody can read, list or change anything in \
                this bucket."
            .into();
    }
    let mut notes = Vec::new();
    if allows().any(of_anyone) {
        if !allows().all(of_anyone) {
            notes.push("they get only what a statement allows \"*\"");
        }
        if policy.statements.iter().any(|s| !s.allow) {
            notes.push("what is denied to anybody is denied to them too");
        }
    } else {
        notes.push("no statement allows \"*\", so they can read, list and change nothing");
    }
    let mut said = Vec::new();
    if !notes.is_empty() {
        said.push(format!(
            "For requests without an identity: {}. Those are requests with a long-lived access \
             key, and with a certificate but no token.",
            notes.join("; ")
        ));
    }
    let group = |who: &Who| matches!(who, Who::Group { .. });
    if (policy.statements.iter()).any(|s| !s.allow && s.who.iter().any(group)) {
        said.push(TICKETS.to_owned());
    }
    said.join(" ")
}

/// Whether `said` has the shape of a policy as far as what reads it is less strict: it takes
/// a list of values for an object, and an object for a word.
fn has_shape(said: &serde_json::Value) -> bool {
    use serde_json::Value;
    let statement = |s: &Value| {
        let effect = s.get("Effect").is_none_or(Value::is_string);
        s.is_object() && effect
    };
    said.is_object()
        && match said.get("Statement") {
            Some(Value::Array(all)) => all.iter().all(statement),
            Some(one) => statement(one),
            None => true,
        }
}

/// What `text` says of the bucket called `bucket`.
///
/// # Errors
/// Why it is refused, for whoever wrote it.
pub fn read(text: &str, bucket: &str) -> Result<Policy, String> {
    let too_long = || format!("a policy has at most {MAX_BYTES} bytes, white space aside");
    if text.len() > MAX_TEXT {
        return Err(too_long());
    }
    let said: SaidPolicy = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let shape = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if !has_shape(&shape) {
        return Err("a policy and each statement are objects, and an effect is a word".into());
    }
    if let Some(version) = &said.version {
        if ![VERSION, EARLIER_VERSION].contains(&version.as_str()) {
            return Err(format!("the version is {VERSION}, not {version:?}"));
        }
    }
    let count = said.statement.0.len();
    if count == 0 || count > MAX_STATEMENTS {
        return Err(format!(
            "a policy has one to {MAX_STATEMENTS} statements; \
             without any it would let nobody through"
        ));
    }
    let statements = said.statement.0.into_iter().enumerate().map(|(i, said)| {
        let label = said.sid.as_ref().map(|label| format!(" ({label:?})"));
        let label = label.unwrap_or_default();
        statement(said, bucket).map_err(|why| format!("statement {}{label}: {why}", i + 1))
    });
    let policy = Policy {
        label: said.id,
        statements: statements.collect::<Result<_, _>>()?,
    };
    // As it is kept, so what is shown can be set again.
    if serde_json::to_string(&said_of(&policy, bucket)).map_or(0, |text| text.len()) > MAX_BYTES {
        return Err(too_long());
    }
    Ok(policy)
}

fn said_of(policy: &Policy, bucket: &str) -> SaidPolicy {
    let statements = policy.statements.iter().map(|s| SaidStatement {
        sid: s.label.clone(),
        effect: if s.allow { Effect::Allow } else { Effect::Deny },
        principal: match s.who.as_slice() {
            [Who::Anyone] => Principal::Anyone,
            these => Principal::These(these.iter().map(told_who).collect()),
        },
        action: Many(told_actions(s.rights)),
        resource: Many(s.names.iter().map(|n| told_resource(n, bucket)).collect()),
    });
    SaidPolicy {
        version: Some(VERSION.into()),
        id: policy.label.clone(),
        statement: Many(statements.collect()),
    }
}

/// A text that says what `policy` says of the bucket called `bucket`. [`read`] reads it.
///
/// # Panics
/// Never: names and texts can all be written.
#[must_use]
pub fn write(policy: &Policy, bucket: &str) -> String {
    let said = said_of(policy, bucket);
    serde_json::to_string_pretty(&said).expect("texts, and lists of them")
}

#[cfg(test)]
mod tests;
