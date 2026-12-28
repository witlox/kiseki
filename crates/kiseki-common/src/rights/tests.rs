use proptest::prelude::*;

use super::*;

pub(in crate::rights) const IDP: &str = "https://idp.example";
const RIGHTS: [Right; 7] = [
    Right::Read,
    Right::Write,
    Right::Delete,
    Right::List,
    Right::Add,
    Right::Pass,
    Right::ChangeRights,
];

fn id(subject: &str, groups: &[&str]) -> Identity {
    Identity {
        issuer: IDP.into(),
        subject: subject.into(),
        groups: groups
            .iter()
            .map(|g| (*g).to_owned())
            .collect::<Vec<_>>()
            .into(),
    }
}

const TENANT: crate::ids::OrgId = crate::ids::OrgId(uuid::Uuid::nil());

fn user(subject: &str) -> Requester {
    Requester::identified(TENANT, id(subject, &[]))
}

fn one(subject: &str) -> Who {
    Who::Identity {
        issuer: IDP.into(),
        subject: subject.into(),
    }
}

fn group(name: &str) -> Who {
    Who::Group {
        issuer: IDP.into(),
        name: name.into(),
    }
}

fn entry(who: Who, allow: bool, rights: &[Right]) -> Entry {
    Entry {
        who,
        allow,
        rights: Rights::of(rights),
        applies_to: AppliesTo::ITSELF,
    }
}

/// A namespace that lets everybody through, with this policy.
fn open(policy: Option<Policy>) -> NamespaceRights {
    NamespaceRights {
        list: vec![entry(Who::Anyone, true, &[Right::Pass])],
        policy,
    }
}

/// Whether `requester` has `right` on something with `list`, in an open
/// namespace.
fn on(list: &[Entry], requester: &Requester, right: Right) -> bool {
    let place = Place::In {
        list,
        directories: &[],
    };
    granted(requester, right, place, &open(None), "x")
}

#[test]
fn an_empty_list_gives_nobody_anything() {
    for right in RIGHTS {
        assert!(!on(&[], &user("alice"), right), "{right:?}");
        assert!(
            !on(&[], &Requester::unidentified(TENANT), right),
            "{right:?}"
        );
    }
}

#[test]
fn the_first_entry_that_names_the_right_decides() {
    let list = [
        entry(one("bob"), false, &[Right::Write]),
        entry(one("bob"), true, &[Right::Read, Right::Write]),
    ];
    assert!(on(&list, &user("bob"), Right::Read));
    assert!(!on(&list, &user("bob"), Right::Write));
}

#[test]
fn a_group_is_for_its_members_and_a_provider_names_its_own() {
    let list = [
        entry(one("bob"), true, &[Right::Read]),
        entry(group("staff"), true, &[Right::Read]),
    ];
    let reads = |who: Identity| on(&list, &Requester::identified(TENANT, who), Right::Read);
    assert!(reads(id("bob", &[])));
    assert!(reads(id("alice", &["other", "staff"])));
    assert!(!reads(id("alice", &["other"])));
    let mut stranger = id("bob", &["staff"]);
    stranger.issuer = "https://other.example".into();
    assert!(!reads(stranger));
}

#[test]
fn leaving_the_token_out_does_not_pass_a_deny() {
    let list = [
        entry(one("bob"), false, &[Right::Read]),
        entry(Who::Anyone, true, &[Right::Read]),
    ];
    assert!(!on(&list, &user("bob"), Right::Read));
    assert!(!on(&list, &Requester::unidentified(TENANT), Right::Read));
    assert!(on(&list, &user("alice"), Right::Read));
}

#[test]
fn an_entry_for_what_is_made_below_says_nothing_of_the_directory() {
    let mut e = entry(one("alice"), true, &[Right::Read]);
    e.applies_to = AppliesTo {
        itself: false,
        files: true,
        directories: true,
    };
    assert!(!on(&[e], &user("alice"), Right::Read));
}

#[test]
fn whatever_is_above_has_to_let_through_the_namespace_too() {
    let list = [entry(Who::Every, true, &[Right::Read])];
    let passes = [entry(Who::Every, true, &[Right::Pass])];
    let ask = |directories: &[&[Entry]], namespace: &NamespaceRights| {
        let place = Place::In {
            list: &list,
            directories,
        };
        granted(&user("alice"), Right::Read, place, namespace, "d/x")
    };
    assert!(ask(&[&passes, &passes], &open(None)));
    assert!(!ask(&[&passes, &[]], &open(None)));
    assert!(!ask(&[&[], &passes], &open(None)));
    let closed = NamespaceRights {
        list: Vec::new(),
        policy: None,
    };
    assert!(!ask(&[&passes], &closed));
}

#[test]
fn who_makes_something_in_a_directory_has_to_get_through_it() {
    let add = entry(one("alice"), true, &[Right::Add, Right::List]);
    let pass = entry(one("alice"), true, &[Right::Pass]);
    let alice = user("alice");
    assert!(!on(std::slice::from_ref(&add), &alice, Right::Add));
    assert!(on(std::slice::from_ref(&add), &alice, Right::List));
    assert!(on(&[add.clone(), pass.clone()], &alice, Right::Add));

    let root = |list: Vec<Entry>, right| {
        let namespace = NamespaceRights { list, policy: None };
        granted(&alice, right, Place::Namespace, &namespace, "x")
    };
    assert!(!root(vec![add.clone()], Right::Add));
    assert!(root(vec![add.clone()], Right::List));
    assert!(root(vec![add, pass], Right::Add));
}

fn statement(who: &[Who], allow: bool, rights: &[Right], names: &[Names]) -> Statement {
    Statement {
        label: None,
        who: who.to_vec(),
        allow,
        rights: Rights::of(rights),
        names: names.to_vec(),
    }
}

#[test]
fn a_policy_is_asked_by_name_and_right_and_its_deny_wins() {
    let list = [entry(Who::Every, true, &RIGHTS)];
    let everything = Names::StartingWith(String::new());
    let policy = Policy {
        label: None,
        statements: vec![
            statement(
                &[one("eve"), one("bob")],
                false,
                &[Right::Read],
                &[
                    Names::Exactly("pay".into()),
                    Names::StartingWith("secret/".into()),
                ],
            ),
            statement(
                &[Who::Anyone],
                true,
                &[Right::Read, Right::List],
                &[everything],
            ),
        ],
    };
    let namespace = open(Some(policy));
    let ask = |who: &Requester, right, name: &str| {
        let place = Place::In {
            list: &list,
            directories: &[],
        };
        granted(who, right, place, &namespace, name)
    };
    for who in ["eve", "bob"] {
        assert!(ask(&user(who), Right::Read, "public/x"), "{who}");
        assert!(ask(&user(who), Right::Read, "payroll"), "{who}");
        assert!(ask(&user(who), Right::List, "secret/"), "{who}");
        assert!(!ask(&user(who), Right::Read, "secret/x"), "{who}");
        assert!(!ask(&user(who), Right::Read, "pay"), "{who}");
    }
    assert!(ask(&user("alice"), Right::Read, "secret/x"));
    // It allows reading and nothing else.
    assert!(!ask(&user("alice"), Right::Delete, "public/x"));
    // Of a way it is not asked.
    assert!(ask(&user("alice"), Right::Pass, "secret/"));
}

#[test]
fn a_policy_gives_nothing_and_an_empty_one_refuses_everything() {
    let all = Names::StartingWith(String::new());
    let generous = Policy {
        label: None,
        statements: vec![statement(&[Who::Anyone], true, &RIGHTS, &[all])],
    };
    let list = [entry(Who::Every, true, &[Right::Read])];
    let ask = |list: &[Entry], policy: Policy| {
        let place = Place::In {
            list,
            directories: &[],
        };
        granted(&user("alice"), Right::Read, place, &open(Some(policy)), "x")
    };
    assert!(ask(&list, generous.clone()));
    assert!(!ask(&[], generous));
    assert!(!ask(&list, Policy::default()));
}

#[test]
fn the_admin_may_change_rights_everywhere_and_do_nothing_else() {
    let closed = NamespaceRights {
        list: Vec::new(),
        policy: Some(Policy::default()),
    };
    let below = Place::In {
        list: &[],
        directories: &[&[]],
    };
    let admin = Requester::tenant_admin(TENANT, id("root", &[]));
    for place in [Place::Namespace, below] {
        for right in RIGHTS {
            let ask = |who: &Requester| granted(who, right, place, &closed, "x");
            assert_eq!(ask(&admin), right == Right::ChangeRights, "{right:?}");
            assert!(!ask(&user("root")), "{right:?}");
            assert!(!ask(&Requester::unidentified(TENANT)), "{right:?}");
        }
    }
}

#[test]
fn nothing_prints_whom_it_names() {
    let e = entry(one("alice"), true, &[Right::Read]);
    let n = Names::Exactly("salaries".into());
    let who = Requester::identified(TENANT, id("alice", &["board"]));
    let all = format!("{who:?} {e:?} {n:?} {:?}", group("board"));
    for secret in ["alice", "board", "salaries", "idp"] {
        assert!(!all.contains(secret), "{all}");
    }
}

/// An older node reads what a newer one stored. It must not take the part that
/// it knows for the whole.
#[test]
fn what_is_not_understood_is_an_error() {
    let list = vec![entry(one("alice"), false, &[Right::Read])];
    let stored = NamespaceRights {
        list,
        policy: Some(Policy {
            label: None,
            statements: vec![statement(
                &[group("staff")],
                false,
                &[Right::Write],
                &[Names::Exactly("pay".into())],
            )],
        }),
    };
    let json = serde_json::to_string(&stored).unwrap();
    let read = |json: &str| serde_json::from_str::<NamespaceRights>(json);
    assert_eq!(read(&json).unwrap(), stored);
    for (known, newer) in [
        ("\"rights\":1", "\"rights\":129"),
        ("\"itself\":true", "\"itself\":true,\"links\":true"),
        ("\"allow\":false,", "\"allow\":false,\"until\":5,"),
        ("\"subject\":", "\"kind\":\"job\",\"subject\":"),
        ("{\"Group\"", "{\"Role\""),
        ("{\"Exactly\"", "{\"Matching\""),
        ("\"statements\":", "\"mode\":1,\"statements\":"),
        ("\"policy\":", "\"owner\":1,\"policy\":"),
    ] {
        assert!(json.contains(known), "{known} in {json}");
        assert!(read(&json.replacen(known, newer, 1)).is_err(), "{newer}");
    }
}

/// D18 a second time, as the theorem writes it: by searching, not by folding.
/// The two agreeing on random questions is what the bridge does not prove.
mod second_reading {
    use super::*;

    fn counts(who: &Who, allow: bool, r: &Requester) -> bool {
        let Some(i) = &r.identity else {
            return *who == Who::Anyone || !allow;
        };
        match who {
            Who::Every | Who::Anyone => true,
            Who::Identity { issuer, subject } => (issuer, subject) == (&i.issuer, &i.subject),
            Who::Group { issuer, name } => {
                *issuer == i.issuer
                    && match &i.groups {
                        Groups::Known(groups) => groups.iter().any(|g| g == name),
                        Groups::Unknown => !allow,
                    }
            }
        }
    }

    fn list(l: &[Entry], r: &Requester, x: Right) -> bool {
        l.iter()
            .find(|e| e.applies_to.itself && e.rights.has(x) && counts(&e.who, e.allow, r))
            .is_some_and(|e| e.allow)
    }

    fn policy(p: &Policy, r: &Requester, x: Right, name: &str) -> bool {
        let mut allowed = false;
        for s in p.statements.iter().filter(|s| s.rights.has(x)) {
            let named = s.names.iter().any(|n| match n {
                Names::Namespace => {
                    x == Right::List || (x == Right::ChangeRights && name.is_empty())
                }
                Names::Exactly(e) => e == name,
                Names::StartingWith(p) => {
                    !name.is_empty() && name.strip_prefix(p.as_str()).is_some()
                }
            });
            if named && s.who.iter().any(|w| counts(w, s.allow, r)) {
                if !s.allow {
                    return false;
                }
                allowed = true;
            }
        }
        allowed
    }

    pub fn granted(
        r: &Requester,
        x: Right,
        place: Place<'_>,
        ns: &NamespaceRights,
        name: &str,
    ) -> bool {
        if r.tenant_admin && x == Right::ChangeRights {
            return true;
        }
        let mut through: Vec<&[Entry]> = Vec::new();
        let target = match place {
            Place::Namespace => &ns.list[..],
            Place::In { list, directories } => {
                through.push(&ns.list);
                through.extend(directories);
                list
            }
        };
        if x == Right::Add {
            through.push(target);
        }
        list(target, r, x)
            && through.iter().all(|l| list(l, r, Right::Pass))
            && (x == Right::Pass || ns.policy.as_ref().is_none_or(|p| policy(p, r, x, name)))
    }
}

fn issuers() -> impl Strategy<Value = String> {
    prop_oneof![4 => Just(IDP.to_owned()), 1 => Just("https://other.example".to_owned())]
}

fn whos() -> impl Strategy<Value = Who> {
    prop_oneof![
        (issuers(), "[ab]").prop_map(|(issuer, subject)| Who::Identity { issuer, subject }),
        (issuers(), "[gh]").prop_map(|(issuer, name)| Who::Group { issuer, name }),
        Just(Who::Every),
        Just(Who::Anyone),
    ]
}

pub(in crate::rights) fn requesters() -> impl Strategy<Value = Requester> {
    let ids = || {
        let known = prop::collection::vec("[ghi]", 0..3).prop_map(Groups::Known);
        let groups = prop_oneof![3 => known, 1 => Just(Groups::Unknown)];
        (issuers(), "[abc]", groups).prop_map(|(issuer, subject, groups)| Identity {
            issuer,
            subject,
            groups,
        })
    };
    prop_oneof![
        1 => Just(Requester::unidentified(TENANT)),
        3 => ids().prop_map(|id| Requester::identified(TENANT, id)),
        1 => ids().prop_map(|id| Requester::tenant_admin(TENANT, id)),
    ]
}

/// Mostly large sets, or hardly anything is ever granted.
fn right_sets() -> impl Strategy<Value = Rights> {
    prop_oneof![Just(Rights::ALL), (0u8..=0x7f).prop_map(Rights)]
}

pub(in crate::rights) fn lists() -> impl Strategy<Value = Vec<Entry>> {
    let applies =
        (prop::bool::weighted(0.8), any::<bool>()).prop_map(|(itself, files)| AppliesTo {
            itself,
            files,
            directories: files,
        });
    let entries = (whos(), prop::bool::weighted(0.7), right_sets(), applies).prop_map(
        |(who, allow, rights, applies_to)| Entry {
            who,
            allow,
            rights,
            applies_to,
        },
    );
    prop::collection::vec(entries, 0..5)
}

fn policies() -> impl Strategy<Value = Policy> {
    let names = prop_oneof![
        Just(Names::Namespace),
        "[xy]{0,2}".prop_map(Names::Exactly),
        "[xy]{0,1}".prop_map(Names::StartingWith),
    ];
    let statements = (
        prop::collection::vec(whos(), 0..3),
        prop::bool::weighted(0.7),
        right_sets(),
        prop::collection::vec(names, 0..3),
    )
        .prop_map(|(who, allow, rights, names)| Statement {
            label: None,
            who,
            allow,
            rights,
            names,
        });
    let policy = |statements| Policy {
        label: None,
        statements,
    };
    prop::collection::vec(statements, 0..5).prop_map(policy)
}

fn namespaces() -> impl Strategy<Value = NamespaceRights> {
    (lists(), prop::option::of(policies()))
        .prop_map(|(list, policy)| NamespaceRights { list, policy })
}

/// `who`, by a credential that does not say their groups.
fn without_groups(who: &Requester) -> Option<Requester> {
    let mut identity = who.identity()?.clone();
    identity.groups = Groups::Unknown;
    Some(Requester::identified(TENANT, identity))
}

#[test]
fn whose_groups_nobody_knows_is_in_each_that_is_denied() {
    let alice = without_groups(&user("alice")).unwrap();
    let all = entry(Who::Every, true, &[Right::Read]);
    let staff = |allow| entry(group("staff"), allow, &[Right::Read]);
    assert!(!on(&[staff(true)], &alice, Right::Read));
    assert!(!on(&[staff(false), all.clone()], &alice, Right::Read));
    assert!(on(&[all.clone(), staff(false)], &alice, Right::Read));
    let elsewhere = Who::Group {
        issuer: "https://other.example".into(),
        name: "staff".into(),
    };
    let elsewhere = entry(elsewhere, false, &[Right::Read]);
    assert!(on(&[elsewhere, all], &alice, Right::Read));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    /// Theorem `unknown_groups_least`.
    #[test]
    fn not_to_say_the_groups_gains_nothing(
        who in requesters(), ns in namespaces(), list in lists(), right in 0..RIGHTS.len(),
        name in "[xy]{0,2}",
    ) {
        let Some(less) = without_groups(&who) else { return Ok(()) };
        let place = Place::In { list: &list, directories: &[] };
        let right = RIGHTS[right];
        if granted(&less, right, place, &ns, &name) {
            prop_assert!(granted(&who, right, place, &ns, &name));
        }
    }

    #[test]
    fn it_decides_as_the_second_reading(
        who in requesters(), namespace in namespaces(), list in lists(),
        above in prop::collection::vec(lists(), 0..3), name in "[xy]{0,2}",
    ) {
        let directories: Vec<&[Entry]> = above.iter().map(Vec::as_slice).collect();
        let below = Place::In { list: &list, directories: &directories };
        for place in [Place::Namespace, below] {
            for right in RIGHTS {
                prop_assert_eq!(
                    granted(&who, right, place, &namespace, &name),
                    second_reading::granted(&who, right, place, &namespace, &name),
                    "{:?} on {:?}", right, place
                );
            }
        }
    }

    #[test]
    fn the_unidentified_never_have_more(
        who in requesters(), namespace in namespaces(), list in lists(), name in "[xy]{0,2}",
    ) {
        let below = Place::In { list: &list, directories: &[] };
        for place in [Place::Namespace, below] {
            for right in RIGHTS {
                let ask = |r: &Requester| granted(r, right, place, &namespace, &name);
                prop_assert!(!ask(&Requester::unidentified(TENANT)) || ask(&who));
            }
        }
    }

    #[test]
    fn a_policy_never_gives(
        who in requesters(), namespace in namespaces(), list in lists(), name in "[xy]{0,2}",
    ) {
        let without = NamespaceRights { policy: None, ..namespace.clone() };
        let place = Place::In { list: &list, directories: &[] };
        for right in RIGHTS {
            let ask = |ns: &NamespaceRights| granted(&who, right, place, ns, &name);
            prop_assert!(!ask(&namespace) || ask(&without));
        }
    }
}

/// ADR-059 D8: what counts for a namespace that nobody has set rights for.
#[test]
fn what_nobody_set_is_open_only_where_it_is_said() {
    let nobody = Requester::unidentified(TENANT);
    let allowed = |stored: Option<NamespaceRights>, unset: Unset| {
        let (namespace, source) = in_force(stored, unset);
        let may = RIGHTS.map(|right| granted(&nobody, right, Place::Namespace, &namespace, ""));
        (may, source)
    };
    for (development, has_settings, may, source) in [
        (true, false, [true; 7], Source::Development),
        // Its settings end that.
        (true, true, [false; 7], Source::Nothing),
        (false, false, [false; 7], Source::Nothing),
        (false, true, [false; 7], Source::Nothing),
    ] {
        let state = Unset {
            development,
            has_settings,
        };
        assert_eq!(allowed(None, state), (may, source), "{state:?}");
        // One that is set counts, an empty one too.
        let empty = NamespaceRights {
            list: vec![],
            policy: None,
        };
        assert_eq!(allowed(Some(empty), state), ([false; 7], Source::Stored));
    }
}

#[test]
fn a_namespace_is_made_by_whom_the_tenant_lets() {
    let admin = Requester::tenant_admin(TENANT, id("admin", &[]));
    let (alice, nobody) = (user("alice"), Requester::unidentified(TENANT));
    let settings = TenantRights {
        who_makes_namespaces: vec![entry(one("alice"), true, &[Right::Add])],
        new_namespace: vec![],
    };
    for development in [false, true] {
        assert!(may_make_namespace(&admin, None, development));
        assert!(may_make_namespace(&admin, Some(&settings), development));
        assert_eq!(may_make_namespace(&alice, None, development), development);
        assert_eq!(may_make_namespace(&nobody, None, development), development);
        assert!(may_make_namespace(&alice, Some(&settings), development));
        assert!(!may_make_namespace(
            &user("bob"),
            Some(&settings),
            development
        ));
        assert!(!may_make_namespace(&nobody, Some(&settings), development));
    }
    // Another right does not do.
    let reads = TenantRights {
        who_makes_namespaces: vec![entry(one("alice"), true, &[Right::Read])],
        ..settings
    };
    assert!(!may_make_namespace(&alice, Some(&reads), true));
}

#[test]
fn an_entry_that_does_nothing_is_a_fault() {
    let good = entry(one("alice"), true, &[Right::Read]);
    assert_eq!(entry_fault(&good), None);
    assert_eq!(entry_fault(&entry(Who::Anyone, false, &RIGHTS)), None);
    assert!(entry_fault(&entry(Who::Every, true, &[])).is_some());
    let mut nowhere = good.clone();
    nowhere.applies_to.itself = false;
    assert!(entry_fault(&nowhere).is_some());
    assert!(entry_fault(&entry(one(""), true, &[Right::Read])).is_some());
    for (issuer, fits) in [
        ("https://a", true),
        ("https://a:8443/b", true),
        ("certificate", true),
        ("https://a#b", false),
        ("https://a?b", false),
        ("https://a b", false),
        ("https://", false),
        ("https:///b", false),
        ("http://a", false),
        ("a", false),
        ("", false),
    ] {
        let mut entry = good.clone();
        entry.who = Who::Group {
            issuer: issuer.into(),
            name: "g".into(),
        };
        assert_eq!(entry_fault(&entry).is_none(), fits, "{issuer}");
    }
}

/// `deny … add files` before `allow every add this` would let those in whom it
/// is to keep out.
#[test]
fn an_entry_about_makers_is_about_making() {
    let good = entry(one("alice"), false, &[Right::Add]);
    assert_eq!(maker_fault(&good), None);
    assert!(maker_fault(&entry(one("alice"), false, &[Right::Read])).is_some());
    let mut below = good.clone();
    (below.applies_to.itself, below.applies_to.files) = (false, true);
    assert!(maker_fault(&below).is_some());
    assert!(maker_fault(&entry(one(""), true, &[Right::Add])).is_some());
}

#[test]
fn what_is_made_gets_what_is_for_things_of_its_kind() {
    let for_ = |itself, files, directories| Entry {
        applies_to: AppliesTo {
            itself,
            files,
            directories,
        },
        ..entry(Who::Every, false, &[Right::Read])
    };
    let gets = |above: Entry, directory| {
        let list = inherited(&[above], directory);
        list.first().map(|e| {
            (
                e.applies_to.itself,
                e.applies_to.files,
                e.applies_to.directories,
            )
        })
    };
    let only_itself = Some((true, false, false));
    assert_eq!(gets(for_(true, false, false), false), None);
    assert_eq!(gets(for_(true, false, false), true), None);
    assert_eq!(gets(for_(true, true, true), false), only_itself);
    assert_eq!(
        gets(for_(false, true, true), true),
        Some((true, true, true))
    );
    assert_eq!(gets(for_(true, false, true), false), None);
    assert_eq!(
        gets(for_(true, false, true), true),
        Some((true, false, true))
    );
    // For files however deep: the directory on the way hands it on.
    let on_the_way = Some((false, true, false));
    assert_eq!(gets(for_(true, true, false), true), on_the_way);
    assert_eq!(gets(for_(false, true, false), false), only_itself);
}

#[test]
fn what_is_inherited_keeps_its_order_and_whom_it_names() {
    let below = AppliesTo {
        itself: false,
        files: true,
        directories: true,
    };
    let deny = Entry {
        applies_to: below,
        ..entry(one("mallory"), false, &[Right::Read])
    };
    let here = entry(Who::Every, true, &[Right::Write]);
    let allow = Entry {
        applies_to: below,
        ..entry(Who::Every, true, &[Right::Read])
    };
    let list = inherited(&[deny, here, allow], false);
    assert!(!on(&list, &user("mallory"), Right::Read));
    assert!(on(&list, &user("alice"), Right::Read));
    assert!(!on(&list, &user("alice"), Right::Write));
}

/// Whatever a credential may say: only the server itself is the cluster.
#[test]
fn nobody_from_outside_has_a_right_in_the_clusters_own_namespace() {
    use crate::ids::OrgId;
    let everything = entry(Who::Anyone, true, &RIGHTS);
    let without = entry(Who::Every, true, &RIGHTS);
    let open = NamespaceRights {
        list: vec![everything, without],
        policy: None,
    };
    let outside = [
        Requester::unidentified(OrgId::CLUSTER),
        Requester::identified(OrgId::CLUSTER, id("eve", &[])),
        Requester::tenant_admin(OrgId::CLUSTER, id("eve", &[])),
    ];
    for right in RIGHTS {
        let may = |who: &Requester| granted(who, right, Place::Namespace, &open, "a");
        assert!(!outside.iter().any(may), "{right:?}");
        assert!(may(&Requester::cluster()));
        assert!(may(&user("ann")));
        // The cluster's own namespace has no list, and the cluster needs none.
        let none = NamespaceRights::default();
        let cluster = Requester::cluster();
        assert!(granted(&cluster, right, Place::Namespace, &none, "a"));
    }
}
