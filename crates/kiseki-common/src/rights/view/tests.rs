//! @lemma I-Acc7. Owner, group and mode are a view of the list, and setting them gives
//! nobody but the owner a right that the new mode does not show.

use proptest::prelude::*;

use super::super::entry_fault;
use super::super::made_by;
use super::super::tests::{lists as any_lists, requesters, IDP};
use super::*;

const NS: OrgId = OrgId(uuid::Uuid::nil());

fn alice() -> Identity {
    Identity {
        issuer: IDP.into(),
        subject: "alice".into(),
        groups: Vec::new().into(),
    }
}

fn the(name: &str) -> Who {
    Who::Identity {
        issuer: IDP.into(),
        subject: name.into(),
    }
}

fn staff() -> Who {
    Who::Group {
        issuer: IDP.into(),
        name: "staff".into(),
    }
}

fn gives(who: Who, rights: &[Right]) -> Entry {
    Entry {
        who,
        allow: true,
        rights: Rights::of(rights),
        applies_to: AppliesTo {
            itself: true,
            files: true,
            directories: true,
        },
    }
}

fn is_owner(list: &[Entry], who: &Requester) -> bool {
    let named = |i: &Identity| Who::Identity {
        issuer: i.issuer.clone(),
        subject: i.subject.clone(),
    };
    who.identity().map(named).as_ref() == owner(list)
}

fn all() -> [Right; 7] {
    [
        Right::Read,
        Right::Write,
        Right::Delete,
        Right::List,
        Right::Add,
        Right::Pass,
        Right::ChangeRights,
    ]
}

/// Lists that can be stored.
fn lists() -> impl Strategy<Value = Vec<Entry>> {
    any_lists().prop_map(|mut list| {
        list.retain(|entry| entry_fault(entry).is_none());
        list
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(5000))]

    /// What `ls` shows after `chmod` is what counts, for everybody but the owner.
    #[test]
    fn a_mode_hides_nothing(
        list in lists(), who in requesters(), bits in 0u32..0o1000, directory in any::<bool>(),
    ) {
        let new = with_mode(&list, bits, directory);
        prop_assert_eq!(owner(&new), owner(&list));
        prop_assert_eq!(group(&new), group(&list));
        let now = |right| list_allows(&new, &who, right);
        let before = |right| list_allows(&list, &who, right);
        // `ls` has no letter for these two; they go with the ones it has.
        let unshown = [(4, Right::Read), (2, Right::Write)].into_iter().filter(|_| directory);
        for (bit, right) in shown_by(directory).into_iter().chain(unshown) {
            if now(right) && !is_owner(&list, &who) {
                let in_it = |i: &Identity| {
                    let of = |name: &String| Who::Group { issuer: i.issuer.clone(), name: name.clone() };
                    i.groups.said().unwrap_or_default().iter().any(|name| Some(&of(name)) == group(&list))
                };
                let named = |who: &Requester| list.iter().any(|e| {
                    let i = who.identity();
                    e.allow && match &e.who {
                        Who::Identity { issuer, subject } =>
                            i.is_some_and(|i| i.issuer == *issuer && i.subject == *subject),
                        Who::Group { issuer, name } =>
                            i.is_some_and(|i| i.issuer == *issuer && i.groups.count_for(name, true)),
                        Who::Every | Who::Anyone => false,
                    }
                });
                // By an entry of their own that was there, narrowed to what is shown.
                let by_name = named(&who) && before(right);
                let as_one_of_it = who.identity().is_some_and(in_it) || by_name;
                let shown = bits & bit != 0 || (as_one_of_it && bits & bit << 3 != 0);
                prop_assert!(shown, "{:?}", right);
            }
            // Never opened to whoever shows no identity.
            if who.identity().is_none() {
                prop_assert!(before(right) || !now(right), "{:?}", right);
            }
        }
        if !is_owner(&list, &who) {
            prop_assert!(!now(Right::ChangeRights));
            // What a mode does not speak of is not given to anybody.
            for right in all() {
                if !in_a_mode(directory).has(right) {
                    prop_assert!(before(right) || !now(right), "{:?}", right);
                }
            }
        }
    }

    /// Whom an entry of their own, or of a group of theirs that is not the thing's, denies
    /// something, does not get it by a mode.
    #[test]
    fn a_mode_undoes_no_denial(
        list in lists(), who in requesters(), bits in 0u32..0o1000, directory in any::<bool>(),
    ) {
        let Some(them) = who.identity() else { return Ok(()) };
        let new = with_mode(&list, bits, directory);
        let class = [owner(&list).cloned(), group(&list).cloned()];
        let about = |e: &&Entry| e.applies_to.itself && match &e.who {
            Who::Identity { issuer, subject } =>
                them.issuer == *issuer && them.subject == *subject,
            Who::Group { issuer, name } =>
                them.issuer == *issuer && them.groups.count_for(name, false),
            Who::Every | Who::Anyone => true,
        };
        for right in all() {
            let first = list.iter().filter(about).find(|e| e.rights.has(right));
            let Some(first) = first.filter(|e| !e.allow) else { continue };
            let of_all = matches!(first.who, Who::Every | Who::Anyone);
            if !of_all && !class.contains(&Some(first.who.clone())) && !is_owner(&list, &who) {
                prop_assert!(!list_allows(&new, &who, right), "{:?}", right);
            }
        }
    }

    /// It shows what was set, as far as there is somebody to show it of.
    #[test]
    fn a_mode_is_what_was_set(
        list in lists(), bits in 0u32..0o1000, directory in any::<bool>(),
    ) {
        let shows = mode(&with_mode(&list, bits, directory), directory);
        prop_assert_eq!(shows & 7, bits & 7);
        let groups = if group(&list).is_some() { bits >> 3 & 7 } else { bits & 7 };
        prop_assert_eq!(shows >> 3 & 7, groups);
        if let Some(who) = owner(&list) {
            let writes = !directory && list_allows(&list, &somebody(Some(who)), Right::Write);
            let owners = bits >> 6 & 7 | if writes { 2 } else { 0 };
            prop_assert_eq!(shows >> 6, owners);
        }
    }

    /// What is made below gets what it got before.
    #[test]
    fn a_mode_is_not_handed_down(
        list in lists(), bits in 0u32..0o1000, directory in any::<bool>(),
    ) {
        let new = with_mode(&list, bits, true);
        prop_assert_eq!(
            super::super::inherited(&new, directory),
            super::super::inherited(&list, directory)
        );
    }

    /// Setting it again changes nothing for anybody, and the list does not go on growing.
    /// The second time it can get the entry that only names the group, where one that said
    /// the same as another is gone.
    #[test]
    fn a_mode_set_twice_is_set_once(
        list in lists(), who in requesters(), bits in 0u32..0o1000, directory in any::<bool>(),
    ) {
        let once = with_mode(&list, bits, directory);
        let twice = with_mode(&once, bits, directory);
        prop_assert!(twice.len() <= once.len() + 1);
        prop_assert_eq!(&with_mode(&twice, bits, directory), &twice);
        for right in all() {
            prop_assert_eq!(list_allows(&twice, &who, right), list_allows(&once, &who, right));
        }
    }

    /// Making something with a mode takes rights away or leaves them, and gives none but
    /// to its maker.
    #[test]
    fn a_new_thing_is_opened_by_no_mode(
        above in lists(), who in requesters(), bits in 0u32..0o1000, directory in any::<bool>(),
    ) {
        let list = made_by(Some(&Identity { subject: "a".into(), ..alice() }), &above, directory);
        let new = made_with(&list, bits, directory);
        for right in all() {
            let now = list_allows(&new, &who, right);
            prop_assert!(!now || list_allows(&list, &who, right) || is_owner(&list, &who));
        }
        if bits % 0o10 == 0 {
            prop_assert_eq!(mode(&new, directory) & 7, 0);
        }
    }

    /// `chown` and `chgrp` open nothing to whoever shows no identity.
    #[test]
    fn a_new_owner_or_group_is_no_opening(list in lists(), directory in any::<bool>()) {
        let nobody = Requester::unidentified(NS);
        let new = [
            with_owner(&list, &Identity { subject: "a".into(), ..alice() }, directory),
            with_group(&list, IDP, "g", directory),
        ];
        for new in new.into_iter().flatten() {
            for right in all() {
                prop_assert!(
                    list_allows(&list, &nobody, right) || !list_allows(&new, &nobody, right)
                );
            }
        }
    }

    /// After `chgrp` it has that group, and shows the same mode and owner. Nobody can do more
    /// but who was in the group before or is now, and of these nobody whom an entry denies it.
    #[test]
    fn a_new_group_lets_in_nobody_who_is_denied(
        list in lists(), who in requesters(), directory in any::<bool>(),
    ) {
        let new_group = Who::Group { issuer: IDP.into(), name: "g".into() };
        let old = group(&list).cloned();
        let denies = |e: &Entry| e.applies_to.itself && !e.allow && e.who == new_group;
        let Some(new) = with_group(&list, IDP, "g", directory) else {
            prop_assert!(list.iter().any(denies));
            return Ok(());
        };
        prop_assert_eq!(group(&new), Some(&new_group));
        prop_assert_eq!(owner(&new), owner(&list));
        prop_assert_eq!(mode(&new, directory), mode(&list, directory));
        for below in [false, true] {
            let handed_on = super::super::inherited;
            prop_assert_eq!(handed_on(&new, below), handed_on(&list, below));
        }
        let about = |e: &Entry, whom: &Who| e.applies_to.itself && e.who == *whom;
        let Some(them) = who.identity() else { return Ok(()) };
        let is = |whom: &Who| match whom {
            Who::Identity { issuer, subject } =>
                them.issuer == *issuer && them.subject == *subject,
            Who::Group { issuer, name } =>
                them.issuer == *issuer && them.groups.count_for(name, false),
            Who::Every | Who::Anyone => true,
        };
        let moved = old.as_ref().is_some_and(is) || is(&new_group);
        for right in all() {
            if !list_allows(&new, &who, right) || list_allows(&list, &who, right) {
                continue;
            }
            prop_assert!(moved, "{:?}", right);
            let others = list.iter().filter(|e| !old.as_ref().is_some_and(|old| about(e, old)));
            let mut others = others.filter(|e| e.applies_to.itself && e.rights.has(right));
            if let Some(first) = others.find(|e| is(&e.who)) {
                // What is denied everybody, the group had all the same.
                let of_all = matches!(first.who, Who::Every | Who::Anyone);
                prop_assert!(first.allow || of_all, "{:?}", right);
            }
        }
    }

    /// After `chown` it is theirs, and nobody else can do more.
    #[test]
    fn a_new_owner_is_the_owner(
        list in lists(), who in requesters(), directory in any::<bool>(),
    ) {
        let new_owner = Identity { subject: "a".into(), ..alice() };
        let Some(new) = with_owner(&list, &new_owner, directory) else {
            let whom = the("a");
            prop_assert!(list.iter().any(|e| !e.allow && e.applies_to.itself));
            prop_assert!(owner(&list) != Some(&whom));
            return Ok(());
        };
        prop_assert_eq!(owner(&new), Some(&the("a")));
        let old = owner(&list).cloned();
        let is_old = who.identity().is_some_and(|i| {
            let subject = i.subject.clone();
            old == Some(Who::Identity { issuer: i.issuer.clone(), subject })
        });
        if !is_owner(&new, &who) && !is_old {
            for right in all() {
                prop_assert!(!list_allows(&new, &who, right) || list_allows(&list, &who, right));
            }
        }
    }

    /// Whom the first entry shuts out stays out, whatever modes and groups the thing gets, in
    /// whatever order. So does whoever shows no identity.
    #[test]
    fn whom_the_first_entry_denies_stays_out(
        list in lists(), group_is in any::<bool>(), directory in any::<bool>(),
        changes in proptest::collection::vec((0u32..0o1000, 0usize..4), 1..8),
    ) {
        let (name, whom) = if group_is { ("nobody", interns()) } else { ("bob", the("bob")) };
        let mut list = list;
        list.insert(0, denies(whom, &all()));
        let them = of(name, &["interns", "g", "h", "staff"]);
        let nobody = Requester::unidentified(NS);
        for (bits, group) in changes {
            let new = match ["g", "h", "interns"].get(group) {
                Some(name) => with_group(&list, IDP, name, directory),
                None => Some(with_mode(&list, bits, directory)),
            };
            list = new.unwrap_or(list);
            for right in all() {
                prop_assert!(!list_allows(&list, &them, right), "{:?}", right);
                prop_assert!(!list_allows(&list, &nobody, right), "{:?}", right);
            }
        }
        prop_assert!(list.len() < 30, "{}", list.len());
    }
}

/// A shared directory of many people: closing it to others, or a mode that shows what is
/// there, takes no more room.
#[test]
fn a_long_list_takes_a_mode() {
    let reads = |n: usize| gives(the(&format!("user{n}")), &[Right::List, Right::Pass]);
    let mut above: Vec<_> = (0..50).map(reads).collect();
    above.push(gives(Who::Every, &[Right::List, Right::Pass]));
    let list = made_by(Some(&alice()), &above, true);
    for new in [
        made_with(&list, 0o750, true),
        with_mode(&list, 0o755, true),
        with_group(&list, IDP, "staff", true).unwrap(),
    ] {
        assert!(new.len() <= list.len() + 3, "{}", new.len());
    }
}

/// Interns are locked out in front, and an older entry still lets them in: that one says
/// nothing, so they are not the group, and neither `chmod` nor `chgrp` lets them in.
#[test]
fn a_group_that_is_locked_out_is_not_the_group() {
    let above = [
        gives(interns(), &[Right::Read]),
        gives(Who::Every, &[Right::Read]),
    ];
    let mut list = made_by(Some(&alice()), &above, false);
    assert_eq!(group(&list), Some(&interns()));
    list.insert(0, denies(interns(), &all()));
    let intern = of("ivan", &["interns"]);
    for bits in [0o640, 0o644, 0o664] {
        let new = with_mode(&list, bits, false);
        assert!(!list_allows(&new, &intern, Right::Read), "{bits:o}");
    }
    let staffs = with_group(&list, IDP, "staff", false).unwrap();
    assert!(!list_allows(&staffs, &intern, Right::Read));
    assert_eq!(with_group(&staffs, IDP, "interns", false), None);
}

/// Alice gives the file to a group that Bob is in, whom an entry denies it.
#[test]
fn a_new_group_does_not_let_bob_in() {
    let bob = of("bob", &["staff"]);
    let not_bob = || denies(the("bob"), &[Right::Read]);
    let every = |right| gives(Who::Every, &[right]);
    for above in [
        vec![every(Right::Delete), not_bob(), every(Right::Read)],
        vec![
            gives(interns(), &[Right::Read]),
            not_bob(),
            every(Right::Read),
        ],
    ] {
        let list = made_by(Some(&alice()), &above, false);
        let new = with_group(&list, IDP, "staff", false).unwrap();
        assert!(!list_allows(&new, &bob, Right::Read));
        assert!(list_allows(&new, &of("sue", &["staff"]), Right::Read));
        assert_eq!((group(&new), mode(&new, false)), (Some(&staff()), 0o644));
    }
}

/// It would be nobody's.
#[test]
fn who_may_not_change_it_does_not_become_the_owner() {
    let mut list = made_by(Some(&alice()), &[], false);
    list.insert(0, denies(the("bob"), &[Right::ChangeRights]));
    let bob = Identity {
        subject: "bob".into(),
        ..alice()
    };
    assert_eq!(with_owner(&list, &bob, false), None);
}

#[test]
fn what_programs_do_with_a_mode() {
    let team = vec![gives(staff(), &[Right::Read, Right::Write, Right::Delete])];
    let list = made_by(Some(&alice()), &team, false);
    assert_eq!(owner(&list), Some(&the("alice")));
    assert_eq!(mode(&list, false), 0o660);
    // An editor makes it as every program does; the team's directory decides.
    assert_eq!(made_with(&list, 0o644, false), list);
    // A compiler makes a program.
    assert_eq!(mode(&made_with(&list, 0o755, false), false), 0o760);
    // `tar` and a umask of 027: the team as before, and nobody else.
    let every = gives(Who::Every, &[Right::Read, Right::Delete]);
    let open = made_by(Some(&alice()), &[team[0].clone(), every], false);
    assert_eq!(mode(&open, false), 0o664);
    let closed = made_with(&open, 0o640, false);
    assert_eq!(mode(&closed, false), 0o660);
    let stranger = somebody(None);
    assert!(list_allows(&closed, &stranger, Right::Delete));
    // Something private is private.
    let private = made_with(&list, 0o600, false);
    assert_eq!(mode(&private, false), 0o600);
    // The team can still remove it: that is a right to the place.
    assert!(list_allows(
        &private,
        &somebody(Some(&staff())),
        Right::Delete
    ));

    // `cp -p` and `rsync`: first whose, then the mode.
    let list = made_by(Some(&alice()), &[], false);
    let grouped = with_group(&list, IDP, "staff", false).unwrap();
    assert_eq!(
        (group(&grouped), mode(&grouped, false)),
        (Some(&staff()), 0o600)
    );
    let shared = with_mode(&grouped, 0o640, false);
    assert_eq!(mode(&shared, false), 0o640);
    let bob = Identity {
        subject: "bob".into(),
        ..alice()
    };
    let given = with_owner(&shared, &bob, false).unwrap();
    assert_eq!(
        (owner(&given), mode(&given, false)),
        (Some(&the("bob")), 0o640)
    );
    let of_alice = Requester::identified(NS, alice());
    assert!(all()
        .iter()
        .all(|right| !list_allows(&given, &of_alice, *right)));
    // Read-only, and the program that said so goes on writing.
    let closed = with_mode(&given, 0o444, false);
    assert!(list_allows(
        &closed,
        &somebody(Some(&the("bob"))),
        Right::Write
    ));
    assert!(!list_allows(
        &closed,
        &somebody(Some(&staff())),
        Right::Write
    ));
    // Not for a request without an identity.
    assert!(!list_allows(
        &closed,
        &Requester::unidentified(NS),
        Right::Read
    ));
}

/// Bob may not read, though he is of the staff. No mode of Alice's changes that.
#[test]
fn whom_an_entry_denies_stays_out() {
    let not_bob = Entry {
        allow: false,
        ..gives(the("bob"), &[Right::Read])
    };
    let team = [not_bob, gives(staff(), &[Right::Read])];
    let list = made_by(Some(&alice()), &team, false);
    let bob = Requester::identified(
        NS,
        Identity {
            subject: "bob".into(),
            groups: vec!["staff".into()].into(),
            ..alice()
        },
    );
    for bits in [0o640, 0o644, 0o666] {
        let new = with_mode(&list, bits, false);
        assert_eq!(mode(&new, false), bits);
        assert!(!list_allows(&new, &bob, Right::Read), "{bits:o}");
    }
}

/// Everybody may set the times of the directory, and Bob nothing. A mode that keeps that from
/// the staff does it at once, though Bob's entry comes after what everybody has.
#[test]
fn a_mode_shuts_the_group_out_before_everybody_is_let_in() {
    let list = [
        gives(staff(), &[Right::List, Right::Write]),
        gives(Who::Every, &[Right::Read, Right::Write]),
        denies(the("bob"), &all()),
    ];
    let new = with_mode(&list, 0o706, true);
    for right in [Right::Read, Right::Write, Right::List, Right::Add] {
        assert!(!list_allows(&new, &of("sue", &["staff"]), right));
        assert!(!list_allows(&new, &of("bob", &[]), Right::Add));
        assert!(list_allows(&new, &of("carol", &[]), right));
    }
    // An owner who is of the staff keeps what is theirs.
    let owned = [&list[..], &[gives(the("alice"), &all())]].concat();
    let new = with_mode(&owned, 0o706, true);
    assert_eq!(owner(&new), Some(&the("alice")));
    for right in all() {
        assert!(list_allows(&new, &of("alice", &["staff"]), right));
    }
}

fn denies(who: Who, rights: &[Right]) -> Entry {
    Entry {
        allow: false,
        ..gives(who, rights)
    }
}

fn of(subject: &str, groups: &[&str]) -> Requester {
    let groups = groups
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .into();
    let identity = Identity {
        subject: subject.into(),
        groups,
        ..alice()
    };
    Requester::identified(NS, identity)
}

fn interns() -> Who {
    Who::Group {
        issuer: IDP.into(),
        name: "interns".into(),
    }
}

/// A denial after the group was allowed the same decides for requests without an identity
/// only. With another group it still does.
#[test]
fn a_new_group_opens_nothing_to_nobody() {
    let nobody = Requester::unidentified(NS);
    let list = [
        gives(staff(), &[Right::Read]),
        denies(staff(), &[Right::Read]),
        gives(Who::Anyone, &[Right::Read]),
    ];
    assert!(!list_allows(&list, &nobody, Right::Read));
    let new = with_group(&list, IDP, "interns", false).unwrap();
    assert!(!list_allows(&new, &nobody, Right::Read));
    assert!(list_allows(&new, &of("carol", &["interns"]), Right::Read));
}

/// A group that is only denied something is not the group of the thing, so neither `chmod`
/// nor `chgrp` takes the denial away.
#[test]
fn a_group_that_is_denied_is_not_the_group() {
    let above = [denies(interns(), &all()), gives(Who::Every, &[Right::Read])];
    let list = made_by(Some(&alice()), &above, false);
    assert_eq!((group(&list), mode(&list, false)), (None, 0o644));
    let intern = of("ivan", &["interns", "staff"]);
    for bits in [0o644, 0o664, 0o666] {
        let new = with_mode(&list, bits, false);
        assert!(!list_allows(&new, &intern, Right::Read), "{bits:o}");
        assert!(!list_allows(&new, &intern, Right::Write), "{bits:o}");
    }
    let grouped = with_group(&list, IDP, "staff", false).unwrap();
    assert_eq!(group(&grouped), Some(&staff()));
    assert!(!list_allows(&grouped, &intern, Right::Read));
    let grouped = with_mode(&grouped, 0o660, false);
    assert!(!list_allows(&grouped, &intern, Right::Read));
    assert!(list_allows(&grouped, &of("sue", &["staff"]), Right::Write));
}

/// Bob is denied something after his group was allowed something else.
#[test]
fn a_denial_after_the_group_stays() {
    let above = [
        gives(staff(), &[Right::Read]),
        denies(the("bob"), &[Right::Write]),
        gives(Who::Every, &[Right::Read, Right::Write]),
    ];
    let list = made_by(Some(&alice()), &above, false);
    let bob = of("bob", &["staff"]);
    assert!(list_allows(&list, &bob, Right::Read));
    let new = with_mode(&list, mode(&list, false), false);
    assert_eq!((group(&new), mode(&new, false)), (Some(&staff()), 0o666));
    assert!(list_allows(&new, &bob, Right::Read));
    assert!(!list_allows(&new, &bob, Right::Write));
    // The group stays the group while it has nothing.
    let closed = with_mode(&new, 0o606, false);
    assert_eq!(
        (group(&closed), mode(&closed, false)),
        (Some(&staff()), 0o606)
    );
}

/// `read` of a directory shows its rights list, and `ls` has no letter for it.
#[test]
fn a_closed_directory_shows_nobody_its_list() {
    let above = [gives(
        Who::Every,
        &[Right::Read, Right::Write, Right::List, Right::Pass],
    )];
    let list = made_by(Some(&alice()), &above, true);
    let other = of("carol", &[]);
    let kept = with_mode(&list, 0o755, true);
    assert!(list_allows(&kept, &other, Right::Read));
    assert!(!list_allows(&kept, &other, Right::Write));
    let closed = with_mode(&list, 0o711, true);
    assert!(!list_allows(&closed, &other, Right::Read));
    // The owner goes on as before: their client sets its times and its mode.
    let owner = of("alice", &[]);
    for right in all() {
        assert!(list_allows(&with_mode(&list, 0o700, true), &owner, right));
    }
}

/// A shared directory lets the team in, and its files are no programs for that.
#[test]
fn a_file_gets_nothing_that_is_for_directories() {
    let team = [gives(staff(), &[Right::Pass, Right::List, Right::Read])];
    let file = made_by(Some(&alice()), &team, false);
    assert_eq!(mode(&file, false), 0o640);
    let directory = made_by(Some(&alice()), &team, true);
    assert_eq!(mode(&directory, true), 0o750);
    assert_eq!(made_by(None, &[gives(staff(), &[Right::Pass])], false), []);
}

/// Something that somebody without an identity made is given an owner.
#[test]
fn a_thing_of_nobody_gets_an_owner() {
    let anyone = vec![gives(Who::Anyone, &[Right::Read])];
    let list = made_by(None, &anyone, false);
    assert_eq!((owner(&list), mode(&list, false)), (None, 0o444));
    assert_eq!(made_with(&list, 0o600, false), list);
    let given = with_owner(&list, &alice(), false).unwrap();
    assert_eq!(
        (owner(&given), mode(&given, false)),
        (Some(&the("alice")), 0o644)
    );
}

/// Whoever comes with a Kerberos ticket is shown as somebody else, not as one of the group.
#[test]
fn whose_groups_are_unknown_is_not_shown_as_in_the_group() {
    let view = View::of(
        &[gives(the("alice"), &all()), gives(staff(), &[Right::Read])],
        false,
    );
    let with = |groups| {
        let identity = Identity { groups, ..alice() };
        view.has_in_group(&Requester::identified(NS, identity))
    };
    assert!(with(vec!["staff".to_owned()].into()));
    assert!(!with(crate::rights::Groups::Unknown) && !with(Vec::new().into()));
}
