//! Owner, group and mode as a view of a rights list (`I-Acc7`, ADR-059 D5).
//!
//! The list is what decides. A mode is worked out from it, and setting one changes it.

use super::{
    list_allows, makers_first, AppliesTo, Entry, Identity, OrgId, Requester, Right, Rights, Who,
};

/// `r`, `w` and `x` of one class. `x` of a file is kept as `pass`, which nothing asks of
/// a file: a server cannot tell running from reading.
fn shown_by(directory: bool) -> [(u32, Right); 3] {
    let (r, w) = if directory {
        (Right::List, Right::Add)
    } else {
        (Right::Read, Right::Write)
    };
    [(4, r), (2, w), (1, Right::Pass)]
}

/// Every right that a mode speaks of.
fn in_a_mode(directory: bool) -> Rights {
    Rights::of(&shown_by(directory).map(|(_, right)| right))
}

/// The rights that these three bits stand for. For a directory they are two more: `read`,
/// which is to be told its attributes and its rights list, and `write`, to set its times.
/// `ls` cannot show them, so a mode never gives them, and takes them with `r` and `w`.
fn reach_of(bits: u32, directory: bool) -> Rights {
    let more = [(4, Right::Read), (2, Right::Write)].into_iter();
    let more = more.filter(|(bit, _)| directory && bits & bit != 0);
    let more = Rights::of(&more.map(|(_, right)| right).collect::<Vec<_>>());
    rights_of(bits, directory).and(more)
}

/// The rights that these three bits show.
fn rights_of(bits: u32, directory: bool) -> Rights {
    let there = shown_by(directory).into_iter();
    let there = there.filter(|(bit, _)| bits & bit != 0);
    Rights::of(&there.map(|(_, right)| right).collect::<Vec<_>>())
}

/// Whose thing it is: the first identity that the list lets change it. None, if somebody
/// without an identity made it.
#[must_use]
pub fn owner(list: &[Entry]) -> Option<&Who> {
    let first = list.iter().find(|entry| {
        let here = entry.allow && entry.applies_to.itself;
        let may = || list_allows(list, &somebody(Some(&entry.who)), Right::ChangeRights);
        here && matches!(entry.who, Who::Identity { .. }) && may()
    });
    first.map(|entry| &entry.who)
}

/// The group that the middle bits are about: the first of which the list says first that it
/// may do something here, or names it without a right ([`names`]). One that it denies
/// something before that is not it: the next mode would let it in.
#[must_use]
pub fn group(list: &[Entry]) -> Option<&Who> {
    let here = || list.iter().filter(|entry| entry.applies_to.itself);
    let is_first = |entry: &&Entry| {
        let first = here().find(|e| e.who == entry.who);
        first.is_some_and(|first| first.allow)
    };
    let mut groups = here().filter(|e| matches!(e.who, Who::Group { .. }));
    groups.find(is_first).map(|entry| &entry.who)
}

/// That `who` is the group, though it may do nothing: `chgrp` comes before `chmod`.
fn names(who: &Who) -> Entry {
    Entry {
        who: who.clone(),
        allow: true,
        rights: Rights::default(),
        applies_to: AppliesTo::ITSELF,
    }
}

/// Somebody of whom the list knows nothing but that they are `whom`.
fn somebody(whom: Option<&Who>) -> Requester {
    let (issuer, subject, groups) = match whom {
        Some(Who::Identity { issuer, subject }) => (issuer.clone(), subject.clone(), Vec::new()),
        // No entry has an empty name (`super::named_fault`).
        Some(Who::Group { issuer, name }) => (issuer.clone(), String::new(), vec![name.clone()]),
        _ => (String::new(), String::new(), Vec::new()),
    };
    let identity = Identity {
        issuer,
        subject,
        groups: groups.into(),
    };
    Requester::identified(OrgId(uuid::Uuid::nil()), identity)
}

/// The permission bits: what the list gives the owner, the group, and somebody whom it
/// does not name.
#[must_use]
pub fn mode(list: &[Entry], directory: bool) -> u32 {
    let of = |whom| {
        let who = somebody(whom);
        let bits = shown_by(directory).into_iter();
        let bits = bits.filter(|(_, right)| list_allows(list, &who, *right));
        bits.fold(0, |bits, (bit, _)| bits | bit)
    };
    of(owner(list)) << 6 | of(group(list)) << 3 | of(None)
}

/// What a list shows of itself as POSIX attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// See [`mode`].
    pub mode: u32,
    /// See [`owner`].
    pub owner: Option<Who>,
    /// See [`group`].
    pub group: Option<Who>,
    /// A number for the group, which tells it from others and not what it is called. 0
    /// until [`Self::numbered`].
    pub group_number: u32,
    /// Whether they who ask may see the list, and with it who these are.
    pub names: bool,
}

impl View {
    /// Of something with this list.
    #[must_use]
    pub fn of(list: &[Entry], directory: bool) -> Self {
        Self {
            mode: mode(list, directory),
            owner: owner(list).cloned(),
            group: group(list).cloned(),
            group_number: 0,
            names: false,
        }
    }

    /// With a number for its group: `hash` of its issuer and name, which must be one that
    /// nobody can work out from a name that they guess. From 2^30 up, where few systems have
    /// groups of their own.
    #[must_use]
    pub fn numbered(self, hash: impl FnOnce(&str, &str) -> u32) -> Self {
        let group_number = match &self.group {
            Some(Who::Group { issuer, name }) => 1 << 30 | hash(issuer, name) >> 2,
            _ => 0,
        };
        Self {
            group_number,
            ..self
        }
    }

    /// Whether `who` is the owner.
    #[must_use]
    pub fn is_owner(&self, who: &Requester) -> bool {
        let Some(Who::Identity { issuer, subject }) = &self.owner else {
            return false;
        };
        who.identity()
            .is_some_and(|id| id.issuer == *issuer && id.subject == *subject)
    }

    /// Whether `who` is in the group.
    #[must_use]
    pub fn has_in_group(&self, who: &Requester) -> bool {
        let Some(Who::Group { issuer, name }) = &self.group else {
            return false;
        };
        who.identity()
            .is_some_and(|id| id.issuer == *issuer && id.groups.count_for(name, true))
    }
}

/// The entries that decide about the thing itself, and those that are for what is made
/// below it. An entry for both is there twice.
fn split(list: &[Entry]) -> (Vec<Entry>, Vec<Entry>) {
    let with = |entry: &Entry, applies_to| Entry {
        applies_to,
        ..entry.clone()
    };
    let here = list.iter().filter(|entry| entry.applies_to.itself);
    let here = here.map(|entry| with(entry, AppliesTo::ITSELF)).collect();
    let below = list.iter().map(|entry| {
        let itself = false;
        with(
            entry,
            AppliesTo {
                itself,
                ..entry.applies_to
            },
        )
    });
    let below = below.filter(|e| e.applies_to.files || e.applies_to.directories);
    (here, below.collect())
}

/// One list of what [`split`] took apart. What is still the same for the thing itself and
/// for what is made below it is one entry again, as a list has room for 64. Neither part
/// changes its order, in which it is decided.
fn joined(here: &[Entry], below: &[Entry]) -> Vec<Entry> {
    let same = |a: &Entry, b: &Entry| a.who == b.who && a.allow == b.allow && a.rights == b.rights;
    // How many can be one, of what is left of each part.
    let mut most = vec![vec![0_usize; below.len() + 1]; here.len() + 1];
    for (h, a) in here.iter().enumerate().rev() {
        for (b, e) in below.iter().enumerate().rev() {
            most[h][b] = if same(a, e) {
                most[h + 1][b + 1] + 1
            } else {
                most[h + 1][b].max(most[h][b + 1])
            };
        }
    }
    let (mut h, mut b) = (0, 0);
    let mut list = Vec::with_capacity(here.len() + below.len());
    while h < here.len() && b < below.len() {
        if same(&here[h], &below[b]) {
            let itself = true;
            let applies_to = AppliesTo {
                itself,
                ..below[b].applies_to
            };
            list.push(Entry {
                applies_to,
                ..here[h].clone()
            });
            (h, b) = (h + 1, b + 1);
        } else if most[h + 1][b] >= most[h][b + 1] {
            list.push(here[h].clone());
            h += 1;
        } else {
            list.push(below[b].clone());
            b += 1;
        }
    }
    list.extend_from_slice(&here[h..]);
    list.extend_from_slice(&below[b..]);
    list
}

/// `list` after `mode` was set (`chmod`).
///
/// Owner, group and `every` get what it shows. Nobody else keeps more of `r`, `w` and `x`
/// than the group or the others have, and nobody but the owner keeps `rights`, with which
/// they could open it again. It never gives a request without an identity anything.
/// Who may `delete` stays as it is: as in POSIX, that is not in a mode. An owner keeps
/// `write` to a file, whatever the mode: programs make a file read-only and then write
/// it. What a directory hands on to things made below it stays too.
///
/// Whom an entry denies something is not let in: what the mode gives the group comes after
/// every such entry. What it keeps from the group comes at the group's place. What the list denied everybody, or the group itself after it had
/// allowed it something, the mode says anew.
#[must_use]
pub fn with_mode(list: &[Entry], mode: u32, directory: bool) -> Vec<Entry> {
    let (owner, group) = (owner(list).cloned(), group(list).cloned());
    let (here, below) = split(list);
    let class = |who: &Who| -> Option<u32> {
        match who {
            Who::Every | Who::Anyone => Some(mode),
            who if Some(who) == owner.as_ref() => Some(mode >> 6),
            who if Some(who) == group.as_ref() => Some(mode >> 3),
            _ => None,
        }
    };
    let after_denials = |before: usize| {
        let mut denials = here.iter().take(before);
        let denial = denials.rposition(|entry| !entry.allow && class(&entry.who).is_none());
        denial.map_or(0, |at| at + 1)
    };
    let first = |who: &Option<Who>| {
        let of_them = |entry: &Entry| Some(&entry.who) == who.as_ref();
        here.iter().position(of_them)
    };
    let owner_at = first(&owner).map(after_denials);
    let group_named = first(&group);
    let group_at = group_named.map(|at| at.max(after_denials(here.len())));
    // What it is denied opens nothing, so that comes as early as the owner lets it: before
    // what everybody has.
    let group_shut = group_named.max(owner_at.filter(|_| group.is_some()));

    let mut new = Vec::with_capacity(list.len() + 6);
    let mut shut = Rights::default();
    let mut to_all = Vec::new();
    for at in 0..=here.len() {
        if let Some(who) = owner.as_ref().filter(|_| owner_at == Some(at)) {
            new.extend(of_the_owner(list, who, mode, group.is_some(), directory));
            new.append(&mut to_all);
        }
        if let Some(who) = &group {
            if group_named == Some(at) {
                new.push(names(who));
            }
            let groups = mode >> 3;
            if group_at == Some(at) {
                new.push(just(who, true, rights_of(groups, directory)));
            }
            if group_shut == Some(at) {
                let not = reach_of(mode, directory).but(reach_of(groups, directory));
                new.push(just(who, false, not));
            }
        }
        if let Some(old) = here.get(at) {
            let of_all = matches!(old.who, Who::Every | Who::Anyone);
            // What everybody is denied here, an entry further down does not give. The mode
            // is about to take this denial away.
            let old = &Entry {
                rights: if old.allow {
                    old.rights.but(shut)
                } else {
                    old.rights
                },
                ..old.clone()
            };
            if of_all && !old.allow {
                shut = shut.and(old.rights);
            }
            if old.allow && Some(&old.who) == owner.as_ref() {
                continue;
            }
            let left = narrowed(old, class(&old.who), mode, group.is_some(), directory);
            // It denies the owner nothing, whom an entry let through before it.
            if of_all && !old.allow && owner_at.is_some_and(|owner_at| at < owner_at) {
                to_all.extend(left);
            } else {
                new.extend(left);
            }
        }
    }
    said_once(&mut new);
    let others = rights_of(mode, directory);
    let nobody = Requester::unidentified(OrgId(uuid::Uuid::nil()));
    let had = shown_by(directory).map(|(_, right)| right).into_iter();
    // Any entry that denies counts for them.
    let denied = |right| new.iter().any(|e: &Entry| !e.allow && e.rights.has(right));
    let had = had.filter(|right| list_allows(list, &nobody, *right) && !denied(*right));
    let had: Vec<_> = had.collect();
    let anyone = others.but(others.but(Rights::of(&had)));
    new.push(just(&Who::Anyone, true, anyone));
    new.push(just(&Who::Every, true, others.but(anyone)));
    joined(&marked(new, group.as_ref()), &below)
}

/// Without the entries that say nothing. The one that only names `group` stays if nothing
/// else says that it is the group.
fn marked(mut list: Vec<Entry>, group: Option<&Who>) -> Vec<Entry> {
    let mark = group.map(names);
    list.retain(|entry| !entry.rights.is_empty() || Some(entry) == mark.as_ref());
    let says = |entry: &&Entry| !entry.rights.is_empty();
    let plain: Vec<_> = list.iter().filter(says).cloned().collect();
    if self::group(&plain) == group {
        plain
    } else {
        list
    }
}

/// What an entry says that one before it says of the same people never decides. Without
/// this a list would grow with every mode.
fn said_once(list: &mut [Entry]) {
    for at in 1..list.len() {
        let (before, from_here) = list.split_at_mut(at);
        let entry = &mut from_here[0];
        for same in before
            .iter()
            .filter(|e| e.allow == entry.allow && e.who == entry.who)
        {
            entry.rights = entry.rights.but(same.rights);
        }
    }
}

fn both(some: Rights, others: Rights) -> Rights {
    some.but(some.but(others))
}

/// An entry about the thing itself.
fn just(who: &Who, allow: bool, rights: Rights) -> Entry {
    Entry {
        allow,
        rights,
        ..names(who)
    }
}

/// The bits that somebody who is not the owner can have by `mode`, as one of the group, if
/// there is one, or of the others.
const fn of_anybody_else(mode: u32, grouped: bool) -> u32 {
    if grouped {
        mode >> 3 | mode
    } else {
        mode
    }
}

/// What the owner gets by `mode`.
fn of_the_owner(
    list: &[Entry],
    who: &Who,
    mode: u32,
    grouped: bool,
    directory: bool,
) -> [Entry; 2] {
    let before = |right: &Right| list_allows(list, &somebody(Some(who)), *right);
    let stay = [
        Right::Delete,
        Right::ChangeRights,
        Right::Write,
        Right::Read,
    ];
    let stay = stay.into_iter().filter(before);
    let stay = stay.filter(|right| directory || *right != Right::Read);
    let stay = Rights::of(&stay.collect::<Vec<_>>());
    let keeps = rights_of(mode >> 6, directory).and(stay);
    let shown = reach_of(of_anybody_else(mode, grouped), directory);
    [just(who, true, keeps), just(who, false, shown.but(keeps))]
}

/// What stays of an entry that was there. `class`: the bits that are about it.
fn narrowed(
    old: &Entry,
    class: Option<u32>,
    mode: u32,
    grouped: bool,
    directory: bool,
) -> Option<Entry> {
    let (modes, reach) = (in_a_mode(directory), reach_of(7, directory));
    let rights = match (class, old.allow) {
        // The mode says it anew.
        (Some(_), false) => old.rights.but(modes),
        (Some(bits), true) => {
            let gone = reach.but(reach_of(bits, directory));
            old.rights.but(modes).but(gone)
        }
        (None, true) => {
            let shown = reach_of(of_anybody_else(mode, grouped), directory);
            old.rights.but(reach.but(shown))
        }
        (None, false) => old.rights,
    };
    let rights = if old.allow {
        rights.without(Right::ChangeRights)
    } else {
        rights
    };
    let entry = Entry {
        rights,
        ..old.clone()
    };
    (!rights.is_empty()).then_some(entry)
}

/// The list of something that is made with `mode`, where `list` is what it would have
/// without one (`super::made_by`).
///
/// A mode that gives the group and the others nothing makes it its maker's alone, and one
/// that gives the others nothing takes from them what is inherited. Any other leaves that: a
/// client has taken its umask from the mode, so `0644` tells nothing of what is wanted in a
/// directory whose group may write. And it opens nothing: `0644` is what every program says.
#[must_use]
pub fn made_with(list: &[Entry], mode: u32, directory: bool) -> Vec<Entry> {
    if owner(list).is_none() {
        return list.to_vec();
    }
    let of_others = mode & 0o077;
    if of_others == 0 {
        // A maker can always go on with what they made.
        return with_mode(list, mode | 0o600, directory);
    }
    let mut list = if mode % 0o10 == 0 {
        closed_to_others(list, directory)
    } else {
        list.to_vec()
    };
    if !directory && mode & 0o100 != 0 {
        let owner = owner(&list).cloned();
        if let Some(entry) = list.iter_mut().find(|e| Some(&e.who) == owner.as_ref()) {
            entry.rights = entry.rights.and(Rights::of(&[Right::Pass]));
        }
    }
    list
}

/// Without what the mode's last three bits show, for everybody. Whom it names keeps what they
/// have. Who may delete it stays, as in [`with_mode`].
fn closed_to_others(list: &[Entry], directory: bool) -> Vec<Entry> {
    let (mut here, below) = split(list);
    let gone = reach_of(7, directory).and(Rights::of(&[Right::ChangeRights]));
    for entry in &mut here {
        if entry.allow && matches!(entry.who, Who::Every | Who::Anyone) {
            entry.rights = entry.rights.but(gone);
        }
    }
    let group = group(list);
    joined(&marked(here, group), &below)
}

/// `list` after the thing was given to `new` (`chown`), who gets what its owner had. The
/// owner before has only what else the list gives them.
///
/// An entry that denies `new` something stays, as it also decides for a request without an
/// identity (`I-Acc4`). `None`: it denies them to change the list, so that it would be
/// nobody's.
#[must_use]
pub fn with_owner(list: &[Entry], new: &Identity, directory: bool) -> Option<Vec<Entry>> {
    let named = Who::Identity {
        issuer: new.issuer.clone(),
        subject: new.subject.clone(),
    };
    let list = match owner(list) {
        None => makers_first(Some(new), list.to_vec(), directory),
        Some(old) => in_place_of(list, old, &named),
    };
    (owner(&list) == Some(&named)).then_some(list)
}

/// `list` with `new` wherever it names `old`. What else it allowed `new` goes.
fn in_place_of(list: &[Entry], old: &Who, new: &Who) -> Vec<Entry> {
    let stays = |entry: &&Entry| entry.who == *old || entry.who != *new || !entry.allow;
    let renamed = |entry: &Entry| Entry {
        who: if entry.who == *old { new } else { &entry.who }.clone(),
        ..entry.clone()
    };
    list.iter().filter(stays).map(renamed).collect()
}

/// `list` after its group became `new` (`chgrp`), which gets here what the group had, and is
/// denied what that was denied. If there was none, that is what everybody has. So the mode
/// stays as it is. What a directory hands on to things made below it stays too.
///
/// Whom an entry denies something is not let in by being in the new group: what that gets
/// comes after every such entry that decides anything. `None`: one of them denies `new`
/// itself something, and as the group it would lose that with the next mode.
#[must_use]
pub fn with_group(list: &[Entry], issuer: &str, name: &str, directory: bool) -> Option<Vec<Entry>> {
    let new = Who::Group {
        issuer: issuer.into(),
        name: name.into(),
    };
    let old = group(list).cloned();
    if old.as_ref() == Some(&new) {
        return Some(list.to_vec());
    }
    let (here, below) = split(list);
    if here.iter().any(|entry| entry.who == new && !entry.allow) {
        return None;
    }
    let of_all = |entry: &Entry| matches!(entry.who, Who::Every | Who::Anyone);
    let is_old = |entry: &Entry| Some(&entry.who) == old.as_ref();
    // What the group is allowed and denied by its own entries, and what is decided for all
    // before they say anything.
    let (mut allowed, mut denied) = (Rights::default(), Rights::default());
    for right in ALL {
        let decides = |e: &&Entry| e.rights.has(right) && (of_all(e) || is_old(e));
        match here.iter().find(decides) {
            Some(entry) if !is_old(entry) => {}
            Some(entry) if entry.allow => allowed = allowed.and(Rights::of(&[right])),
            Some(_) => denied = denied.and(Rights::of(&[right])),
            None => {}
        }
    }
    if old.is_none() {
        allowed = rights_of(mode(list, directory), directory);
    }
    // An entry that denies the group what it was allowed before counts for a request without
    // an identity.
    let of_old = here.iter().filter(|entry| is_old(entry) && !entry.allow);
    let of_nobody = of_old.fold(Rights::default(), |all, e| all.and(e.rights));
    let gets = |rights: Rights| {
        let of_nobody = both(rights, of_nobody);
        [just(&new, true, rights), just(&new, false, of_nobody)]
    };
    let named_at = here.iter().position(is_old).unwrap_or(here.len());
    let mut list = Vec::with_capacity(here.len() + 6);
    let mut left = allowed;
    for (at, entry) in here.iter().enumerate() {
        if at == named_at {
            list.extend([names(&new), just(&new, false, denied)]);
        }
        if of_all(entry) {
            // From here on it is decided for all: this is the last place.
            list.extend(gets(both(left, entry.rights)));
            left = left.but(entry.rights);
        }
        if is_old(entry) {
            let rest = entry.rights.but(allowed).but(denied);
            list.push(just(
                &new,
                false,
                if entry.allow { Rights::default() } else { rest },
            ));
        } else if entry.who != new {
            list.push(entry.clone());
        }
    }
    if named_at == here.len() {
        list.push(names(&new));
    }
    list.extend(gets(left));
    Some(joined(&marked(list, Some(&new)), &below))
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

#[cfg(test)]
mod tests;
