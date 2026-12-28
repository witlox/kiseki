#![allow(clippy::unwrap_used)]

use kiseki_common::ids::OrgId;
use kiseki_common::rights::{inherited, view, Groups, Identity, Requester};
use proptest::prelude::*;

use super::*;

/// What a list decides by itself: the first entry that names who asks. One that denies
/// something is for a request without an identity too, whomever it names.
fn list_allows(list: &[Entry], who: &Requester, right: Right) -> bool {
    let names = |entry: &&Entry| match (&entry.who, who.identity()) {
        (Who::Anyone, _) | (Who::Every, Some(_)) => true,
        (_, None) => !entry.allow,
        (Who::Identity { subject, .. }, Some(who)) => *subject == who.subject,
        (Who::Group { name, .. }, Some(who)) => match who.groups.said() {
            Some(groups) => groups.contains(name),
            None => !entry.allow,
        },
    };
    let here = |entry: &&Entry| entry.applies_to.itself && entry.rights.has(right);
    let first = list.iter().filter(here).find(names);
    first.is_some_and(|entry| entry.allow)
}

const IDP: &str = "https://login.example/realms/a@b";

fn person(name: &str) -> Who {
    Who::Identity {
        issuer: IDP.into(),
        subject: name.into(),
    }
}

fn team(name: &str) -> Who {
    Who::Group {
        issuer: IDP.into(),
        name: name.into(),
    }
}

const ALL: [Right; 7] = [
    Right::Read,
    Right::Write,
    Right::Delete,
    Right::List,
    Right::Add,
    Right::Pass,
    Right::ChangeRights,
];

fn lists() -> impl Strategy<Value = Vec<Entry>> {
    let who = prop_oneof![
        Just(Who::Every),
        Just(Who::Anyone),
        "[ab@% ]{1,3}".prop_map(|n| person(&n)),
        "[gh@% ]{1,3}".prop_map(|n| team(&n)),
        Just(person("a")),
        Just(team("g")),
    ];
    let rights = proptest::sample::subsequence(ALL.to_vec(), 1..=7);
    let to = (any::<bool>(), any::<bool>(), any::<bool>());
    let entry = (who, any::<bool>(), rights, to).prop_filter_map(
        "it is for something",
        |(who, allow, rights, (itself, files, directories))| {
            let entry = Entry {
                who,
                allow,
                rights: Rights::of(&rights),
                applies_to: AppliesTo {
                    itself,
                    files,
                    directories,
                },
            };
            (itself || files || directories).then_some(entry)
        },
    );
    proptest::collection::vec(entry, 0..7)
}

fn requesters() -> impl Strategy<Value = Option<(String, Option<Vec<String>>)>> {
    let groups = proptest::collection::vec("[gh@% ]{1,3}", 0..3);
    let groups = proptest::option::of(groups);
    proptest::option::of(("[ab@% ]{1,3}", groups))
}

fn requester(who: Option<(String, Option<Vec<String>>)>) -> Requester {
    let tenant = OrgId(uuid::Uuid::nil());
    let Some((subject, groups)) = who else {
        return Requester::unidentified(tenant);
    };
    let issuer = IDP.into();
    let identity = Identity {
        issuer,
        subject,
        groups: groups.map_or(Groups::Unknown, Groups::Known),
    };
    Requester::identified(tenant, identity)
}

/// What can be asked of a thing.
fn asked(directory: bool) -> impl Iterator<Item = Right> {
    let of_file = |right: &Right| ![Right::List, Right::Add].contains(right);
    ALL.into_iter().filter(move |r| directory || of_file(r))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    /// What a client reads and sets again decides as before, for everybody, here and for
    /// what is made below.
    #[test]
    fn an_acl_that_is_read_and_set_again_changes_nothing(
        list in lists(), who in requesters(), directory in any::<bool>(),
    ) {
        let who = requester(who);
        let acl = acl_of(&list, directory);
        let Ok(again) = list_of(&acl, directory, (None, None)) else {
            // It says nothing that is about this kind of thing.
            for right in asked(directory) {
                prop_assert!(!list_allows(&list, &who, right));
            }
            return Ok(());
        };
        for right in asked(directory) {
            prop_assert_eq!(list_allows(&again, &who, right), list_allows(&list, &who, right));
        }
        if directory {
            for below in [false, true] {
                let (then, now) = (inherited(&list, below), inherited(&again, below));
                for right in asked(below) {
                    prop_assert_eq!(list_allows(&now, &who, right), list_allows(&then, &who, right));
                }
                // And below that.
                let (then, now) = (inherited(&then, false), inherited(&now, false));
                for right in asked(false).filter(|_| below) {
                    prop_assert_eq!(list_allows(&now, &who, right), list_allows(&then, &who, right));
                }
            }
        }
        // It does not grow each time.
        prop_assert_eq!(acl_of(&again, directory), acl);
    }

    /// Whatever a client sends, nobody gets a right that the ACL does not say.
    #[test]
    fn nothing_is_given_that_was_not_asked_for(
        sent in proptest::collection::vec((0u32..2, 0u32..0x20_0000, any::<bool>()), 0..5),
        directory in any::<bool>(),
    ) {
        let ace = |(kind, mask, group)| Ace {
            kind,
            flags: if group { GROUP } else { 0 },
            mask,
            who: if group { "g@https://i" } else { "a@https://i" }.into(),
        };
        let acl: Vec<Ace> = sent.into_iter().map(ace).collect();
        let Ok(list) = list_of(&acl, directory, (None, None)) else { return Ok(()) };
        let tenant = OrgId(uuid::Uuid::nil());
        let who = Requester::identified(tenant, Identity {
            issuer: "https://i".into(),
            subject: "a".into(),
            groups: vec!["g".into()].into(),
        });
        // RFC 8881 §6.2.1: bit by bit, the first that names it decides.
        let allowed = |bit: u32| {
            let first = acl.iter().find(|ace| ace.mask & bit != 0);
            first.is_some_and(|ace| ace.kind == ALLOW)
        };
        for (right, mask) in bits(directory) {
            let all = (0..32).map(|n| 1 << n).filter(|bit| mask & bit != 0).all(allowed);
            if mask != 0 && list_allows(&list, &who, right) {
                prop_assert!(all, "{:?}", right);
            }
        }
    }
}

fn ace(kind: u32, flags: u32, mask: u32, who: &str) -> Ace {
    let who = who.into();
    Ace {
        kind,
        flags,
        mask,
        who,
    }
}

#[test]
fn a_list_reads_as_an_acl() {
    let all = AppliesTo {
        itself: true,
        files: true,
        directories: true,
    };
    let entry = Entry {
        who: team("the team"),
        allow: true,
        rights: Rights::of(&[Right::Read, Right::List, Right::Pass]),
        applies_to: all,
    };
    let name = "the%20team@https://login.example/realms/a@b";
    let acl = acl_of(std::slice::from_ref(&entry), true);
    let dirs = GROUP | DIRECTORY_INHERIT;
    let files = GROUP | FILE_INHERIT | INHERIT_ONLY;
    let seen = [
        ace(ALLOW, dirs, READ | READ_NAMED | EXECUTE, name),
        ace(ALLOW, files, READ | EXECUTE, name),
    ];
    assert_eq!(acl, seen);
}

/// The group of a thing that gives it nothing stays its group.
#[test]
fn a_group_without_a_right_stays() {
    let alice = Entry {
        who: person("alice"),
        allow: true,
        rights: Rights::ALL,
        applies_to: AppliesTo::ITSELF,
    };
    let list = view::with_group(&[alice], IDP, "team", false).unwrap();
    assert_eq!(view::group(&list), Some(&team("team")));
    let list = view::with_mode(&list, 0o600, false);
    let acl = acl_of(&list, false);
    let now = |of: Who| list_of(&acl, false, (None, Some(&of))).unwrap();
    assert_eq!(view::group(&now(team("team"))), Some(&team("team")));
    // It does not become the group of something by that.
    assert_eq!(view::group(&now(team("others"))), None);
}

#[test]
fn what_cannot_be_kept_is_refused() {
    use Unfit::{BadOwner, Invalid, NotKept};
    let me = "alice@https://login.example";
    let both = (Some(&person("alice")), Some(&team("team")));
    let one = |ace: Ace, directory| list_of(&[ace], directory, both);
    for (why, sent, directory) in [
        // An alarm. One level only. Half of a right.
        (NotKept, ace(2, 0, READ, me), false),
        (NotKept, ace(ALLOW, 0x4 | FILE_INHERIT, READ, me), true),
        (NotKept, ace(ALLOW, 0, 0x2, me), false),
        (NotKept, ace(DENY, 0, 0x4_0000, me), false),
        // To hide the attributes from somebody who may read.
        (NotKept, ace(DENY, 0, READ_ATTRIBUTES, me), false),
        (NotKept, ace(DENY, 0, READ_ACL | READ, me), false),
        // To delete what others put into a directory (`DELETE_CHILD`).
        (NotKept, ace(DENY, 0, 0x40, me), true),
        // Whoever makes something below is not today's owner.
        (NotKept, ace(ALLOW, FILE_INHERIT, READ, "OWNER@"), true),
        (NotKept, ace(ALLOW, 0, READ, "ANONYMOUS@"), false),
        (Invalid, ace(ALLOW, FILE_INHERIT, READ, me), false),
        (Invalid, ace(ALLOW, INHERIT_ONLY, READ, me), true),
        (BadOwner, ace(ALLOW, 0, READ, "1000"), false),
        (BadOwner, ace(ALLOW, 0, READ, "alice@login.example"), false),
        (
            BadOwner,
            ace(ALLOW, 0, READ, "@https://login.example"),
            false,
        ),
        (
            BadOwner,
            ace(ALLOW, 0, READ, "%4@https://login.example"),
            false,
        ),
    ] {
        assert_eq!(one(sent.clone(), directory), Err(why), "{sent:?}");
    }
    assert_eq!(
        list_of(&[ace(ALLOW, 0, READ, "OWNER@")], false, (None, None)),
        Err(NotKept)
    );
    let owner = one(ace(ALLOW, 0, READ | WRITE, "OWNER@"), false).unwrap();
    assert_eq!(owner[0].who, person("alice"));
    let group = one(ace(ALLOW, GROUP, READ, "GROUP@"), false).unwrap();
    assert_eq!(group[0].who, team("team"));
    // Allowed and not kept is less, and no harm.
    let less = one(ace(ALLOW, 0, READ | 0x40 | READ_ATTRIBUTES, me), true).unwrap();
    assert_eq!(less[0].rights, Rights::of(&[Right::List]));
    // For the group that it has, in what is handed on: that says nothing either.
    let ours = name_of(&team("team"));
    let mine = ace(ALLOW, GROUP, READ, &ours);
    let below = ace(ALLOW, GROUP | FILE_INHERIT | INHERIT_ONLY, 0x80, &ours);
    let less = list_of(&[mine.clone(), below], true, both).unwrap();
    assert_eq!(less, list_of(&[mine], true, both).unwrap());
    // If nothing is left, it is not what they meant.
    assert_eq!(one(ace(ALLOW, 0, 0x40, me), true), Err(Invalid));
    assert_eq!(list_of(&[], false, both), Err(Invalid));
}
