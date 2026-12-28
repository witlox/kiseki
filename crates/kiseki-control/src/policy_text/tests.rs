//! @lemma I-Acc4. What a policy's text says is what is judged, or it is refused.
#![allow(clippy::unwrap_used)]

use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Identity, NamespaceRights, Requester};
use serde_json::json;

use super::*;

const IDP: &str = "https://idp.example";

fn person(subject: &str, groups: &[&str]) -> Requester {
    let identity = Identity {
        issuer: IDP.into(),
        subject: subject.into(),
        groups: groups
            .iter()
            .map(|g| (*g).to_owned())
            .collect::<Vec<_>>()
            .into(),
    };
    Requester::identified(OrgId(uuid::Uuid::nil()), identity)
}

fn nobody() -> Requester {
    Requester::unidentified(OrgId(uuid::Uuid::nil()))
}

/// Whether the policy in `text` lets `who` do it.
fn lets(text: &str, who: &Requester, right: Right, name: &str) -> bool {
    let rights = NamespaceRights {
        policy: Some(read(text, "b").unwrap()),
        ..NamespaceRights::default()
    };
    rights.policy_allows(who, right, name)
}

/// One statement: `"*"` may do everything everywhere, but for what `with` says instead.
fn one(with: &serde_json::Value) -> String {
    let mut statement = json!({
        "Effect": "Allow", "Principal": "*", "Action": "*",
        "Resource": ["arn:aws:s3:::b", "arn:aws:s3:::b/*"],
    });
    for (field, value) in with.as_object().unwrap() {
        statement[field] = value.clone();
    }
    json!({"Version": "2012-10-17", "Statement": [statement]}).to_string()
}

fn why(text: &str) -> String {
    read(text, "b").unwrap_err()
}

#[test]
fn a_policy_says_who_may_do_what_on_which_keys() {
    let alice = json!({"Kiseki": format!("identity/{IDP}#alice")});
    let staff = json!({"Kiseki": [format!("group/{IDP}#staff")]});
    let text = json!({"Statement": [
        {"Effect": "Allow", "Principal": {"Kiseki": "every"},
         "Action": ["s3:GetObject", "s3:ListBucket"],
         "Resource": ["arn:aws:s3:::b", "arn:aws:s3:::b/*"]},
        {"Effect": "Allow", "Principal": alice, "Action": "s3:PutObject",
         "Resource": "arn:aws:s3:::b/in/*"},
        {"Effect": "Allow", "Principal": staff, "Action": "S3:deleteobject",
         "Resource": "arn:aws:s3:::b/in/old"},
        {"Sid": "secret", "Effect": "Deny", "Principal": staff, "Action": "s3:*",
         "Resource": "arn:aws:s3:::b/secret/*"},
    ]});
    let text = text.to_string();
    let (alice, bob) = (person("alice", &[]), person("bob", &["staff"]));
    for (who, right, name, wanted) in [
        (&alice, Right::Read, "k", true),
        (&alice, Right::List, "", true),
        (&alice, Right::List, "a/", true),
        (&alice, Right::Add, "in/k", true),
        (&alice, Right::Write, "in/k", true),
        (&alice, Right::Add, "k", false),
        (&alice, Right::Delete, "in/old", false),
        (&alice, Right::Read, "secret/k", true),
        (&bob, Right::Delete, "in/old", true),
        (&bob, Right::Delete, "in/older", false),
        (&bob, Right::Write, "in/k", false),
        (&bob, Right::Read, "secret/k", false),
        (&bob, Right::List, "secret/", false),
        (&nobody(), Right::Read, "k", false),
        (&alice, Right::ChangeRights, "", false),
    ] {
        assert_eq!(lets(&text, who, right, name), wanted, "{right:?} {name:?}");
    }
}

/// `s3:ListBucket` on the bucket is on every directory in it, and nothing else is.
#[test]
fn the_bucket_itself_is_its_directories_to_list() {
    let text = one(&json!({"Resource": "arn:aws:s3:::b"}));
    let alice = person("alice", &[]);
    for name in ["", "a/", "a/b/"] {
        assert!(lets(&text, &alice, Right::List, name), "{name}");
        assert!(!lets(&text, &alice, Right::Read, name), "{name}");
        assert!(!lets(&text, &alice, Right::Add, name), "{name}");
    }
    assert!(lets(&text, &alice, Right::ChangeRights, ""));
    assert!(!lets(&text, &alice, Right::ChangeRights, "a/"));
}

#[test]
fn a_denial_counts_for_who_does_not_say_who_they_are() {
    let mut text: serde_json::Value = serde_json::from_str(&one(&json!({}))).unwrap();
    let deny = one(&json!({
        "Effect": "Deny", "Principal": {"Kiseki": format!("identity/{IDP}#bob")},
    }));
    let deny: serde_json::Value = serde_json::from_str(&deny).unwrap();
    let all = text["Statement"].as_array_mut().unwrap();
    all.push(deny["Statement"][0].clone());
    let text = text.to_string();
    assert!(lets(&text, &person("alice", &[]), Right::Read, "k"));
    assert!(!lets(&text, &person("bob", &[]), Right::Read, "k"));
    assert!(!lets(&text, &nobody(), Right::Read, "k"));
}

/// Each names what is wrong.
#[test]
fn what_is_not_understood_is_refused() {
    for (with, named) in [
        (json!({"Condition": {}}), "`Condition`"),
        (json!({"NotPrincipal": "*"}), "`NotPrincipal`"),
        (json!({"NotAction": "s3:GetObject"}), "`NotAction`"),
        (json!({"NotResource": "arn:aws:s3:::b/k"}), "`NotResource`"),
        (json!({"effect": "Deny"}), "`effect`"),
        (json!({"Effect": "deny"}), "`deny`"),
        (json!({"Principal": "alice"}), "alice"),
        (json!({"Principal": {"AWS": "*"}}), "`AWS`"),
        (
            json!({"Principal": {"Kiseki": "every", "Service": "x"}}),
            "`Service`",
        ),
        (json!({"Principal": {"Kiseki": "*"}}), "a principal is"),
        (json!({"Principal": {"Kiseki": "alice"}}), "a principal is"),
        (
            json!({"Principal": {"Kiseki": "identity/alice"}}),
            "a principal is",
        ),
        (
            json!({"Principal": {"Kiseki": "identity/http://a#b"}}),
            "https",
        ),
        (
            json!({"Principal": {"Kiseki": "identity/https://a#"}}),
            "somebody",
        ),
        (json!({"Principal": {"Kiseki": []}}), "no principal"),
        (json!({"Action": []}), "no action"),
        (json!({"Resource": []}), "no key is named"),
        (json!({"Action": "s3:GetObjectAcl"}), "s3:GetObjectAcl"),
        (json!({"Action": "s3:Get*"}), "s3:Get*"),
        (json!({"Resource": "*"}), "\"*\""),
        (json!({"Resource": "arn:aws:s3:::c/*"}), "arn:aws:s3:::c/*"),
        (json!({"Resource": "arn:aws:s3:::bb"}), "arn:aws:s3:::bb"),
        (json!({"Resource": "arn:aws:s3:::b*"}), "arn:aws:s3:::b*"),
        (json!({"Resource": "arn:aws:s3:::b/"}), "names no key"),
        // Only a directory is listed.
        (
            json!({"Action": "s3:ListBucket", "Resource": "arn:aws:s3:::b/k"}),
            "s3:ListBucket",
        ),
        (json!({"Effect": {"Allow": null}}), "a word"),
        (json!({"Resource": "arn:aws:s3:::b/*/k"}), "wildcard"),
        (json!({"Resource": "arn:aws:s3:::b/k**"}), "wildcard"),
        (json!({"Resource": "arn:aws:s3:::b/k?"}), "wildcard"),
        (json!({"Resource": "arn:aws:s3:::b/${a}/*"}), "variable"),
        (
            json!({"Action": ["s3:ListBucket", "s3:GetObject"], "Resource": "arn:aws:s3:::b"}),
            "s3:GetObject",
        ),
    ] {
        let why = why(&one(&with));
        assert!(why.contains(named), "{with}: {why}");
    }
}

#[test]
fn a_text_that_is_not_a_policy_is_refused() {
    let whole = one(&json!({}));
    let twice = whole.replace(r#""Effect":"Allow""#, r#""Effect":"Deny","Effect":"Allow""#);
    assert_ne!(twice, whole);
    assert!(why(&twice).contains("duplicate field `Effect`"));
    let twice = whole.replace(
        r#""*","Resource""#,
        r#"{"Kiseki":"every","Kiseki":"every"},"Resource""#,
    );
    assert!(why(&twice).contains("duplicate field `Kiseki`"), "{twice}");
    for text in [
        "",
        "{}",
        "[]",
        r#"{"Statement": []}"#,
        r#"["2012-10-17", null, [[null, "Allow", "*", "*", "arn:aws:s3:::b/*"]]]"#,
        r#"{"Statement": [[null, "Allow", "*", "*", "arn:aws:s3:::b/*"]]}"#,
        &whole.replace("2012", "2013"),
        &whole.replace("Version", "version"),
        &format!("{whole} {whole}"),
    ] {
        read(text, "b").unwrap_err();
    }
    for part in ["Effect", "Principal", "Action", "Resource"] {
        let mut text: serde_json::Value = serde_json::from_str(&whole).unwrap();
        text["Statement"][0].as_object_mut().unwrap().remove(part);
        let why = why(&text.to_string());
        assert!(why.contains(&format!("missing field `{part}`")), "{why}");
    }
}

#[test]
fn a_policy_has_a_size() {
    let of = |n: usize| {
        let one: serde_json::Value = serde_json::from_str(&one(&json!({}))).unwrap();
        json!({"Statement": vec![one["Statement"][0].clone(); n]}).to_string()
    };
    read(&of(MAX_STATEMENTS), "b").unwrap();
    assert!(why(&of(MAX_STATEMENTS + 1)).contains("statements"));
    let whole = one(&json!({}));
    let filled = |n: usize| format!("{whole}{}", " ".repeat(n - whole.len()));
    read(&filled(MAX_TEXT), "b").unwrap();
    assert!(why(&filled(MAX_TEXT + 1)).contains("bytes"));
    // White space aside it is as long as it is kept.
    let key = |n: usize| one(&json!({"Resource": format!("arn:aws:s3:::b/{}", "k".repeat(n))}));
    // Without the brackets around the one statement.
    let rest = key(0).len() - 2;
    read(&key(MAX_BYTES - rest), "b").unwrap();
    assert!(why(&key(MAX_BYTES - rest + 1)).contains("bytes"));
}

/// What is shown is indented, and can be set again.
#[test]
fn a_policy_that_is_as_long_as_one_can_be_is_read_as_it_is_written() {
    let many: Vec<String> = (0..4_500).map(|_| "*".into()).collect();
    let short = one(&json!({"Action": many}));
    assert!(short.len() < MAX_BYTES);
    let statement = json!({
        "Effect": "Deny", "Principal": {"Kiseki": [format!("identity/{IDP}#a"), "every"]},
        "Action": ["s3:GetObject", "s3:PutObject"],
        "Resource": ["arn:aws:s3:::b/a", "arn:aws:s3:::b/b"],
    });
    let long = json!({"Statement": vec![statement; 95]}).to_string();
    for text in [short, long] {
        let policy = read(&text, "b").unwrap();
        let shown = write(&policy, "b");
        assert_eq!(read(&shown, "b").unwrap(), policy);
    }
}

/// As in S3: whoever leaves the bucket out gives neither its list nor its rights.
#[test]
fn all_keys_of_a_bucket_are_not_the_bucket() {
    let text = one(&json!({"Resource": "arn:aws:s3:::b/*"}));
    let alice = person("alice", &[]);
    for (right, name, wanted) in [
        (Right::List, "", false),
        (Right::ChangeRights, "", false),
        (Right::List, "a/", true),
        (Right::Read, "k", true),
    ] {
        assert_eq!(
            lets(&text, &alice, right, name),
            wanted,
            "{right:?} {name:?}"
        );
    }
}

#[test]
fn whoever_a_policy_shuts_out_is_told_of() {
    let with = |all: &[serde_json::Value]| {
        let of = |with| -> serde_json::Value { serde_json::from_str(&one(with)).unwrap() };
        let all: Vec<_> = all.iter().map(|w| of(w)["Statement"][0].clone()).collect();
        note(&read(&json!({"Statement": all}).to_string(), "b").unwrap())
    };
    let (all, every) = (json!({}), json!({"Principal": {"Kiseki": "every"}}));
    let deny = json!({"Effect": "Deny", "Resource": "arn:aws:s3:::b/k"});
    let listed = json!({"Action": "s3:ListBucket"});
    assert_eq!(with(std::slice::from_ref(&all)), "");
    for (policy, says) in [
        (vec![deny.clone()], "nobody can read"),
        (vec![every.clone()], "can read, list and change nothing"),
        (
            vec![listed, every.clone()],
            "only what a statement allows \"*\"",
        ),
        (vec![all, deny.clone()], "denied to them too"),
    ] {
        let note = with(&policy);
        assert!(note.contains(says), "{note}");
        assert_eq!(
            note.contains("long-lived"),
            !note.contains("nobody"),
            "{note}"
        );
    }
}

/// Whoever comes with a Kerberos ticket is of unknown groups.
#[test]
fn a_denial_to_a_group_is_told_of() {
    let who = |who: &str| json!({ "Kiseki": [who] });
    let group = who(&format!("group/{IDP}/x#interns"));
    let one_of = who(&format!("identity/{IDP}#a"));
    for (effect, whom, said) in [
        ("Deny", &group, true),
        ("Allow", &group, false),
        ("Deny", &one_of, false),
    ] {
        let with = json!({ "Effect": effect, "Principal": whom });
        let mut policy = read(&one(&json!({})), "b").unwrap();
        policy
            .statements
            .extend(read(&one(&with), "b").unwrap().statements);
        let note = note(&policy);
        assert_eq!(note.contains(crate::rights_text::TICKETS), said, "{note}");
    }
}

/// Tools compare what they stored with what they get.
#[test]
fn what_is_written_says_the_same() {
    let text = json!({"Id": "mine", "Statement": [
        {"Sid": "a", "Effect": "Allow", "Principal": "*",
         "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject", "s3:ListBucket",
                    "kiseki:ChangeRights"],
         "Resource": ["arn:aws:s3:::b", "arn:aws:s3:::b/k", "arn:aws:s3:::b/d/*"]},
        {"Effect": "Deny",
         "Principal": {"Kiseki": ["every", format!("identity/{IDP}#a#b/c"),
                                  format!("group/{IDP}/x#g h")]},
         "Action": "*", "Resource": "arn:aws:s3:::b/*"},
    ], "Version": "2012-10-17"});
    let policy = read(&text.to_string(), "b").unwrap();
    let written = write(&policy, "b");
    assert_eq!(read(&written, "b").unwrap(), policy);
    let written: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(written, text);
}
