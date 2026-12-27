use kiseki_common::ids::{CompositionId, NamespaceId, OrgId, ShardId};
use kiseki_common::rights::{AppliesTo, Identity, Names, Policy, Rights, Statement, Who};
use kiseki_composition::composition::{Composition, CompositionOps as _, CompositionStore};
use kiseki_composition::namespace::Namespace;
use kiseki_composition::node::NodeKind;
use kiseki_composition::rights::JudgedBy;

use super::*;

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
const ISSUER: &str = "https://idp.example";
/// The rights of D17.
const ALL: [Right; 7] = [
    Right::Read,
    Right::Write,
    Right::Delete,
    Right::List,
    Right::Add,
    Right::Pass,
    Right::ChangeRights,
];

fn identity(name: &str) -> Identity {
    Identity {
        issuer: ISSUER.into(),
        subject: name.into(),
        groups: Vec::new(),
    }
}

fn user() -> Requester {
    Requester::identified(TENANT, identity("alice"))
}

fn entry(allow: bool, rights: &[Right], applies_to: AppliesTo) -> Entry {
    Entry {
        who: Who::Every,
        allow,
        rights: Rights::of(rights),
        applies_to,
    }
}

/// A list that gives everybody these rights on the thing itself.
fn gives(rights: &[Right]) -> Vec<Entry> {
    vec![entry(true, rights, AppliesTo::ITSELF)]
}

fn space(list: Vec<Entry>) -> NamespaceRights {
    NamespaceRights { list, policy: None }
}

/// Some row.
fn row() -> Composition {
    let store = CompositionStore::new();
    let ns = NamespaceId(uuid::Uuid::from_u128(1));
    store.add_namespace(Namespace {
        id: ns,
        tenant_id: TENANT,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let id = store.create(ns, Vec::new(), 0).unwrap();
    store.get(id).unwrap()
}

fn there(directory: bool, list: Option<Vec<Entry>>) -> There {
    let mut object = row();
    if directory {
        object.node.kind = NodeKind::Directory;
    }
    There {
        file: CompositionId(uuid::Uuid::from_u128(1)),
        object,
        list,
    }
}

fn dir(name: &str, list: Vec<Entry>) -> (String, There) {
    (name.into(), there(true, Some(list)))
}

fn look(name: &str, directories: Vec<(String, There)>, there: Option<There>) -> Look {
    Look {
        seen: JudgedBy::default(),
        name: name.into(),
        there,
        directories,
    }
}

fn says(who: &Requester, open: &NamespaceRights, look: &Look, wants: Wants) -> Verdict {
    Judge::new(who, open, look).says(wants)
}

/// What gives it on a file, on a directory, on the directory it is in while nothing
/// has the name.
type Row<'a> = (Wants, &'a [Right], &'a [Right], &'a [Right]);

const MAKE_ONE: Wants = Wants::CreateDirectory { over_names: false };
const MAKE_OVER: Wants = Wants::CreateDirectory { over_names: true };
const TAKE: Wants = Wants::TakeName {
    directory: false,
    over_names: false,
};
const TAKE_OVER: Wants = Wants::TakeName {
    directory: true,
    over_names: true,
};

/// D6: which rights an operation needs. It gets them one at a time, on the object
/// and on its directory, and passes everywhere. The rest is refused.
#[test]
fn each_operation_needs_the_rights_of_the_table() {
    use Right::{Add, ChangeRights, Delete, List, Pass, Read, Write};
    let table: [Row<'_>; 14] = [
        (Wants::Read, &[Read], &[Read], &[]),
        (Wants::Attributes, &[Read], &[Read, Pass], &[]),
        // A file is no directory, so the names below it are those of the one above.
        (Wants::Names, &[], &[List], &[List]),
        (Wants::Store, &[Write], &[Write], &[Add]),
        (Wants::Write, &[Write], &[Write], &[]),
        (Wants::Create, &[], &[], &[Add]),
        (MAKE_ONE, &[], &[], &[Add]),
        // Two at once, see below, and so for a name that is taken.
        (MAKE_OVER, &[], &[], &[]),
        (Wants::Remove, &[Delete], &[Delete], &[]),
        (Wants::GiveName, &[Delete], &[Delete], &[]),
        (TAKE, &[], &[], &[Add]),
        (TAKE_OVER, &[], &[], &[]),
        (
            Wants::SeeRights,
            &[Read, ChangeRights],
            &[Read, ChangeRights],
            &[],
        ),
        (Wants::ChangeRights, &[ChangeRights], &[ChangeRights], &[]),
    ];
    let (who, open) = (user(), space(gives(&[Pass])));
    let yes = |above: &[Right], there, wants| {
        let look = look("d/x", vec![dir("d", gives(above))], there);
        says(&who, &open, &look, wants) == Verdict::Yes
    };
    for (wants, file, directory, above) in table {
        for right in ALL {
            for (is_dir, enough) in [(false, file), (true, directory)] {
                let there = Some(there(is_dir, Some(gives(&[right]))));
                let may = yes(&[Pass], there, wants);
                assert_eq!(may, enough.contains(&right), "{wants:?} {right:?} {is_dir}");
            }
            let may = yes(&[Pass, right], None, wants);
            assert_eq!(may, above.contains(&right), "{wants:?} {right:?} above");
        }
    }
    for wants in [MAKE_OVER, TAKE_OVER] {
        assert!(yes(&[Pass, Add, ChangeRights], None, wants));
    }
    // What `list` on the directory shows of a file, and nothing else.
    let closed = || Some(there(false, Some(vec![])));
    assert!(yes(&[Pass, List], closed(), Wants::Attributes));
    // What has the name that is taken goes.
    let taken = |rights| Some(there(false, Some(gives(rights))));
    assert!(yes(&[Pass, Add], taken(&[Delete]), TAKE));
    assert!(!yes(&[Pass], taken(&[Delete]), TAKE));
    assert!(!yes(&[Pass, Add], taken(&[Write]), TAKE));
}

/// D7: `add` stores nothing over an object that is there.
#[test]
fn who_may_add_overwrites_nothing() {
    let (who, open) = (user(), space(gives(&[Right::Pass])));
    let theirs = Some(there(false, Some(vec![])));
    let above = vec![dir("d", gives(&[Right::Pass, Right::Add]))];
    let look = look("d/f", above, theirs);
    assert_eq!(says(&who, &open, &look, Wants::Store), Verdict::Refused);
}

const EVERY: [Wants; 14] = [
    Wants::Read,
    Wants::Attributes,
    Wants::Names,
    Wants::Store,
    Wants::Write,
    Wants::Create,
    MAKE_ONE,
    MAKE_OVER,
    Wants::Remove,
    Wants::GiveName,
    TAKE,
    TAKE_OVER,
    Wants::SeeRights,
    Wants::ChangeRights,
];

/// Every directory on the way has to let through, and so has the namespace,
/// whatever other right they give.
#[test]
fn nobody_gets_past_what_does_not_let_them() {
    let who = user();
    let but_pass: Vec<Right> = ALL.into_iter().filter(|r| *r != Right::Pass).collect();
    for shut in 0..4 {
        let list = |at| gives(if at == shut { &but_pass } else { &ALL });
        let open = space(list(0));
        let above = vec![dir("a", list(1)), dir("a/b", list(2))];
        let look = look("a/b/f", above, Some(there(false, Some(gives(&ALL)))));
        for wants in EVERY {
            let may = says(&who, &open, &look, wants) == Verdict::Yes;
            assert_eq!(may, shut == 3, "{wants:?} {shut}");
        }
    }
}

/// `I-Acc5`: a name that is not there and one that the requester may not know of
/// get the same answer, whichever of them is on the way.
#[test]
fn a_refusal_tells_only_whom_it_may() {
    let who = user();
    let open = |rights: &[Right]| space(gives(rights));
    let file = || Some(there(false, Some(vec![])));
    let changes = [
        Wants::Read,
        Wants::Write,
        Wants::Remove,
        Wants::GiveName,
        Wants::SeeRights,
        Wants::ChangeRights,
    ];
    for (names_shown, told) in [(false, Verdict::NotThere), (true, Verdict::Refused)] {
        let shown: &[Right] = if names_shown {
            &[Right::Pass, Right::List]
        } else {
            &[Right::Pass]
        };
        let (passes, root) = (open(&[Right::Pass]), open(shown));
        for wants in changes {
            // The object refuses.
            let in_dir = look("d/f", vec![dir("d", gives(shown))], file());
            assert_eq!(says(&who, &passes, &in_dir, wants), told);
            let at_root = look("f", vec![], file());
            assert_eq!(says(&who, &root, &at_root, wants), told);
            // Nothing is there, whoever may see the names.
            let none = look("d/f", vec![dir("d", gives(shown))], None);
            assert_eq!(says(&who, &passes, &none, wants), Verdict::NotThere);
            // A directory refuses, whether there is something in it or not.
            for there in [file(), None] {
                let shut = look("d/f", vec![dir("d", vec![])], there);
                assert_eq!(says(&who, &root, &shut, wants), told);
            }
        }
    }
    // Whoever may read it knows that it is there, and may still not change it.
    let readable = Some(there(false, Some(gives(&[Right::Read]))));
    let look = look("f", vec![], readable);
    let passes = open(&[Right::Pass]);
    assert_eq!(says(&who, &passes, &look, Wants::Remove), Verdict::Refused);
}

/// `I-Acc5`: nobody learns from a refused PUT, or its like, whether the name or a
/// directory above it is there.
#[test]
fn a_refused_put_tells_nothing() {
    let (who, open) = (user(), space(gives(&[Right::Pass])));
    let file = || Some(there(false, Some(vec![])));
    let shut = || vec![dir("d", vec![])];
    for wants in EVERY.into_iter().filter(|wants| wants.makes()) {
        for look in [
            look("d/f", vec![], None),
            look("d/f", vec![], file()),
            look("d/f", shut(), None),
            look("d/f", shut(), file()),
        ] {
            assert_eq!(
                says(&who, &open, &look, wants),
                Verdict::Refused,
                "{wants:?}"
            );
        }
    }
}

/// `I-Acc5`: a right on the namespace tells nothing of what is in a directory that
/// does not let its holder through. Only the admin has a way by office.
#[test]
fn who_changes_the_namespaces_rights_sees_no_hidden_name() {
    let who = user();
    for rights in [
        &[Right::ChangeRights][..],
        &[Right::ChangeRights, Right::Pass, Right::List],
    ] {
        let open = space(gives(rights));
        for wants in [Wants::SeeRights, Wants::ChangeRights] {
            let [there, none] = [Some(there(false, Some(vec![]))), None]
                .map(|there| look("d/x", vec![dir("d", vec![])], there))
                .map(|look| says(&who, &open, &look, wants));
            // The namespace refuses, or `d`, of which they know.
            let refused = (Verdict::Refused, Verdict::Refused);
            assert_eq!((there, none), refused, "{rights:?} {wants:?}");
        }
    }
}

/// The topmost directory that refuses is what the answer tells of, not one that it
/// hides.
#[test]
fn a_shut_directory_hides_the_ones_in_it() {
    let (who, open) = (user(), space(gives(&[Right::Pass])));
    let above = vec![dir("a", gives(&[Right::List])), dir("a/b", vec![])];
    let look = look("a/b/f", above, None);
    assert_eq!(says(&who, &open, &look, Wants::Read), Verdict::NotThere);
}

/// D5: a row without a list has what a new one there would get, through as many
/// directories without one as there are.
#[test]
fn a_row_without_a_list_has_what_it_would_inherit() {
    let who = user();
    let below = AppliesTo {
        itself: false,
        files: true,
        directories: false,
    };
    let mut open = gives(&[Right::Pass]);
    let directories = AppliesTo {
        directories: true,
        ..below
    };
    open.push(entry(true, &[Right::Pass], directories));
    open.push(entry(false, &[Right::Read], below));
    open.push(entry(true, &[Right::Read, Right::Write], below));
    let open = space(open);
    let old = |name: &str| (name.to_owned(), there(true, None));
    let look = look(
        "a/b/f",
        vec![old("a"), old("a/b")],
        Some(there(false, None)),
    );
    let judge = Judge::new(&who, &open, &look);
    assert_eq!(judge.says(Wants::Write), Verdict::Yes);
    assert_ne!(
        judge.says(Wants::Read),
        Verdict::Yes,
        "the entry that denies is first"
    );
    // A rename writes this down.
    let entries = [
        entry(true, &[Right::Pass], AppliesTo::ITSELF),
        entry(false, &[Right::Read], AppliesTo::ITSELF),
        entry(true, &[Right::Read, Right::Write], AppliesTo::ITSELF),
    ];
    assert_eq!(judge.list(), Some(&entries[..]));
    assert_eq!(judge.list_above().len(), 3);
}

/// The root's name is empty, its list is the namespace's, and nothing is above it.
#[test]
fn the_root_is_the_namespace() {
    let who = user();
    let root = look("", vec![], None);
    let says = |rights: &[Right], wants| says(&who, &space(gives(rights)), &root, wants);
    assert_eq!(says(&[Right::List], Wants::Names), Verdict::Yes);
    assert_eq!(says(&[Right::Pass], Wants::Names), Verdict::Refused);
    for right in [Right::Pass, Right::Read] {
        assert_eq!(says(&[right], Wants::Attributes), Verdict::Yes);
    }
    assert_eq!(says(&[], Wants::Attributes), Verdict::Refused, "no secret");
    let changes = says(&[Right::List, Right::Pass], Wants::ChangeRights);
    assert_eq!(changes, Verdict::Refused);
    let changes = says(&[Right::ChangeRights], Wants::ChangeRights);
    assert_eq!(changes, Verdict::Yes);
}

/// `I-Acc10`: an object without a name is the admin's to name, and nobody else's,
/// whatever rights they have. It takes no name that something has.
#[test]
fn only_the_admin_names_what_has_no_name() {
    let admin = Requester::tenant_admin(TENANT, identity("admin"));
    let (shut, open) = (space(vec![]), space(gives(&ALL)));
    let free = || look("d/f", vec![dir("d", vec![])], None);
    let wants = Wants::NameUnnamed;
    assert_eq!(says(&admin, &shut, &free(), wants), Verdict::Yes);
    let taken = look("d/f", vec![], Some(there(false, Some(gives(&ALL)))));
    assert_eq!(says(&admin, &open, &taken, wants), Verdict::Refused);
    let at_root = look("f", vec![], None);
    for who in [user(), Requester::unidentified(TENANT)] {
        assert_eq!(says(&who, &open, &at_root, wants), Verdict::Refused);
    }
}

/// `I-Acc10`: by office, and nothing else.
#[test]
fn the_admin_reaches_every_list_and_no_content() {
    let admin = Requester::tenant_admin(TENANT, identity("admin"));
    let shut = space(vec![]);
    let look = |there| look("d/f", vec![dir("d", vec![])], there);
    let hidden = look(Some(there(false, Some(vec![]))));
    for wants in EVERY {
        let may = says(&admin, &shut, &hidden, wants) == Verdict::Yes;
        let by_office = matches!(wants, Wants::ChangeRights | Wants::SeeRights);
        assert_eq!(may, by_office, "{wants:?}");
    }
    let none = says(&admin, &shut, &look(None), Wants::ChangeRights);
    assert_eq!(none, Verdict::NotThere);
}

fn statement(allow: bool, rights: &[Right], names: Names) -> Statement {
    Statement {
        label: None,
        who: vec![Who::Every],
        allow,
        rights: Rights::of(rights),
        names: vec![names],
    }
}

/// Everything is open, and a policy denies `rights` on `names`.
fn all_but(rights: &[Right], names: &[Names]) -> NamespaceRights {
    let mut all = statement(true, &ALL, Names::StartingWith(String::new()));
    all.names.push(Names::Namespace);
    let denied = names.iter().map(|n| statement(false, rights, n.clone()));
    NamespaceRights {
        list: gives(&ALL),
        policy: Some(Policy {
            label: None,
            statements: [all].into_iter().chain(denied).collect(),
        }),
    }
}

/// D6's last column: the name that a policy is asked about.
#[test]
fn a_policy_is_asked_about_the_name_of_the_table() {
    let who = user();
    let asked = |wants, name: &str, is_dir, denied: Right, on: &str| {
        let open = all_but(&[denied], &[Names::Exactly(on.into())]);
        let there = there(is_dir, Some(gives(&ALL)));
        let some = says(&who, &open, &look(name, vec![], Some(there)), wants);
        let none = says(&who, &open, &look(name, vec![], None), wants);
        (some != Verdict::Yes, none != Verdict::Yes)
    };
    let (yes, no) = ((true, true), (false, false));
    // Nothing is there to read, whatever the policy says.
    assert_eq!(asked(Wants::Read, "s/k", false, Right::Read, "s/k"), yes);
    assert!(!asked(Wants::Read, "s/k", false, Right::Read, "s/k/").0);
    assert!(asked(Wants::Remove, "s/k", false, Right::Delete, "s/k").0);
    assert_eq!(asked(Wants::Names, "s/d", true, Right::List, "s/d/"), yes);
    assert_eq!(asked(Wants::Names, "s/d", false, Right::List, "s/d/"), yes);
    assert_eq!(asked(Wants::Names, "", true, Right::List, ""), yes);
    let store = |denied, on| asked(Wants::Store, "s/k", false, denied, on);
    assert_eq!(store(Right::Write, "s/k"), (true, false));
    assert_eq!(store(Right::Add, "s/k"), (false, true));
    assert_eq!(asked(MAKE_ONE, "s/d", true, Right::Add, "s/d/"), yes);
    assert_eq!(asked(MAKE_ONE, "s/d", true, Right::Add, "s/d"), no);
    assert_eq!(
        asked(MAKE_ONE, "s/d", true, Right::ChangeRights, "s/d/"),
        no
    );
    for wants in [MAKE_OVER, TAKE_OVER] {
        assert_eq!(asked(wants, "s/d", true, Right::ChangeRights, "s/d/"), yes);
    }
    assert_eq!(asked(TAKE, "s/k", false, Right::Add, "s/k"), yes);
    let replaces = asked(TAKE, "s/k", false, Right::Delete, "s/k");
    assert_eq!(replaces, (true, false));
}

/// What a client is told of a directory says nothing of the names that a policy
/// lets it make or remove there.
#[test]
fn a_policy_takes_no_hint_away() {
    let who = user();
    for right in [Right::Add, Right::Delete] {
        for name in ["", "d/"] {
            let everywhere = AppliesTo {
                itself: true,
                files: true,
                directories: true,
            };
            let list = vec![entry(true, &ALL, everywhere)];
            let open = NamespaceRights {
                list: list.clone(),
                ..all_but(&[right], &[Names::Exactly(name.into())])
            };
            let made = (!name.is_empty()).then(|| there(true, Some(list)));
            let look = look(name.trim_end_matches('/'), vec![], made);
            let has = Judge::new(&who, &open, &look).rights();
            assert!(has.has(right), "{right:?} {name:?}");
        }
    }
}

/// "Nobody reads `s/*`" is not passed by taking a file out of `s/`. A list need not
/// let whoever renames it read it: it goes with the file.
#[test]
fn a_rename_takes_nothing_past_a_policy() {
    let who = user();
    let its = |rights| look("s/k", vec![], Some(there(false, Some(gives(rights)))));
    let closed = all_but(&[Right::Read], &[Names::StartingWith("s/".into())]);
    let open = all_but(&[], &[]);
    let takes = |open, look| says(&who, open, &look, Wants::GiveName);
    assert_ne!(takes(&closed, its(&ALL)), Verdict::Yes);
    assert_eq!(takes(&open, its(&[Right::Delete])), Verdict::Yes);
    assert_ne!(takes(&open, its(&[Right::Read])), Verdict::Yes);
}

/// Who may list a directory whose name a policy closes learns nothing of what is
/// in it: `s/` is the directory of `s/k` to a policy, whether anybody made one, and
/// of `s/`, which S3 takes as the name of an object.
#[test]
fn a_policy_that_hides_names_hides_what_is_there() {
    let who = user();
    let hides = |on: &str| {
        let names = [Names::Exactly(on.into())];
        let mut open = all_but(&[Right::List], &names);
        let policy = open.policy.as_mut().unwrap();
        let read = statement(false, &[Right::Read], Names::StartingWith("s/".into()));
        policy.statements.push(read);
        open
    };
    let file = |name| look(name, vec![], Some(there(false, Some(gives(&ALL)))));
    for name in ["s/k", "s/"] {
        for wants in [Wants::Read, Wants::Attributes] {
            let hidden = says(&who, &hides("s/"), &file(name), wants);
            assert_eq!(hidden, Verdict::NotThere, "{name} {wants:?}");
        }
        let told = says(&who, &hides("t/"), &file(name), Wants::Read);
        assert_eq!(told, Verdict::Refused, "{name}");
    }
}

/// The names that a listing of `prefix` shows to somebody.
fn shows(
    open: &NamespaceRights,
    prefix: &str,
    directories: Vec<(String, There)>,
    things: Vec<(String, There)>,
) -> Result<Vec<String>, Verdict> {
    let below = Below {
        prefix: prefix.into(),
        directories,
        things,
    };
    let shown = things_shown(&user(), open, below)?;
    Ok(shown.into_iter().map(|(name, _)| name).collect())
}

fn file(name: &str) -> (String, There) {
    (name.into(), there(false, None))
}

const SEES: [Right; 2] = [Right::Pass, Right::List];

/// D6: a listing has sizes and times, so it asks to get through as an attribute does.
#[test]
fn a_listing_shows_only_what_the_way_leads_to() {
    let open = space(gives(&SEES));
    let (list_only, pass_only) = (gives(&[Right::List]), gives(&[Right::Pass]));

    assert_eq!(shows(&open, "", vec![], vec![file("f")]).unwrap(), ["f"]);
    let shut = shows(&space(list_only.clone()), "", vec![], vec![file("f")]);
    assert_eq!(shut.unwrap_err(), Verdict::Refused);
    let of_d = |list: &Vec<Entry>| {
        let above = vec![dir("d", list.clone())];
        shows(&open, "d/", above, vec![file("d/f")])
    };
    assert_eq!(of_d(&gives(&SEES)).unwrap(), ["d/f"]);
    for list in [&list_only, &pass_only] {
        assert_eq!(of_d(list).unwrap_err(), Verdict::Refused);
    }

    // Below, each directory counts, not only the last.
    let deep = |of_a: &Vec<Entry>, of_b: &Vec<Entry>| {
        let things = vec![
            dir("a", of_a.clone()),
            dir("a/b", of_b.clone()),
            file("a/b/f"),
            file("a/g"),
            file("h"),
        ];
        shows(&open, "", vec![], things).unwrap()
    };
    let sees = gives(&SEES);
    assert_eq!(deep(&sees, &sees), ["a", "a/b", "a/b/f", "a/g", "h"]);
    for list in [&list_only, &pass_only] {
        assert_eq!(deep(list, &sees), ["a", "h"]);
        assert_eq!(deep(&sees, list), ["a", "a/b", "a/g", "h"]);
    }
}

/// What nobody made has the rights that it would inherit.
#[test]
fn a_listing_goes_through_directories_that_nobody_made() {
    let below = |rights: &[Right]| {
        let only_directories = AppliesTo {
            itself: false,
            files: false,
            directories: true,
        };
        let mut list = gives(&SEES);
        list.push(entry(true, rights, only_directories));
        list
    };
    let things = || vec![file("a/b/f"), file("h")];
    let shown = shows(&space(below(&SEES)), "", vec![], things());
    assert_eq!(shown.unwrap(), ["a/b/f", "h"]);
    // `a` was made and hides it, however open the namespace is.
    let mut with_a = things();
    with_a.insert(0, dir("a", vec![]));
    let shown = shows(&space(below(&SEES)), "", vec![], with_a);
    assert_eq!(shown.unwrap(), ["a", "h"]);
}

/// D9: a policy hides what is in a directory, at any depth, by the names alone.
#[test]
fn a_policy_hides_names_in_a_listing() {
    let things = || {
        let all = |name| dir(name, gives(&ALL));
        vec![all("a"), all("a/b"), file("a/b/f"), file("a/g"), file("h")]
    };
    let hides = |on: &str| all_but(&[Right::List], &[Names::Exactly(on.into())]);
    let shown = |on| shows(&hides(on), "", vec![], things());
    assert_eq!(shown("none/").unwrap(), ["a", "a/b", "a/b/f", "a/g", "h"]);
    assert_eq!(shown("a/b/").unwrap(), ["a", "a/b", "a/g", "h"]);
    assert_eq!(shown("a/").unwrap(), ["a", "h"]);
    assert!(shown("").is_err());
}

/// A key may begin with a slash. To a policy it is in "/", whichever prefix it is
/// listed by.
#[test]
fn a_policy_hides_the_keys_that_begin_with_a_slash() {
    let things = || vec![file("/f"), file("/g")];
    let hides = |on: &str| all_but(&[Right::List], &[Names::Exactly(on.into())]);
    let mut all = things();
    all.push(file("h"));
    assert_eq!(shows(&hides("/"), "", vec![], all).unwrap(), ["h"]);
    let of_slash = |open: &NamespaceRights| shows(open, "/", vec![], things());
    assert_eq!(of_slash(&hides("/")).unwrap_err(), Verdict::NotThere);
    assert_eq!(of_slash(&hides("none/")).unwrap(), ["/f", "/g"]);
}
