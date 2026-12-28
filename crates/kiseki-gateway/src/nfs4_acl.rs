//! A rights list (ADR-059 D5) as the ACL of `NFSv4` (RFC 8881 §6.2), and back.
//!
//! Both are decided by the first entry that is for whoever asks and names the right, so an
//! entry becomes one ACE, or two where it is for files and for directories: the same bit
//! means another right there. What a list cannot keep exactly is refused, unless leaving
//! it out gives less.

use std::fmt::Write as _;

use kiseki_common::rights::{entry_fault, named_fault, AppliesTo, Entry, Right, Rights, Who};

/// `nfsace4`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ace {
    pub(crate) kind: u32,
    pub(crate) flags: u32,
    pub(crate) mask: u32,
    pub(crate) who: String,
}

/// Why an ACL is not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unfit {
    /// It says something that a rights list cannot keep.
    NotKept,
    /// It names nobody that there could be here.
    BadOwner,
    /// It makes no sense for this thing.
    Invalid,
}

pub(crate) const ALLOW: u32 = 0;
pub(crate) const DENY: u32 = 1;

const FILE_INHERIT: u32 = 0x1;
const DIRECTORY_INHERIT: u32 = 0x2;
const INHERIT_ONLY: u32 = 0x8;
const GROUP: u32 = 0x40;
/// Where an ACE came from. It decides nothing.
const INHERITED: u32 = 0x80;

/// `READ_DATA` of a file, `LIST_DIRECTORY`.
const READ: u32 = 0x1;
/// `WRITE_DATA` and `APPEND_DATA` of a file, `ADD_FILE` and `ADD_SUBDIRECTORY`.
const WRITE: u32 = 0x2 | 0x4;
/// `READ_NAMED_ATTRS`. There are none here. Of a directory it stands for the right `read`,
/// for which `NFSv4` has no bit: whoever has it sees the directory's list.
const READ_NAMED: u32 = 0x8;
/// `WRITE_NAMED_ATTRS`. The same for `write`.
const WRITE_NAMED: u32 = 0x10;
const EXECUTE: u32 = 0x20;
const READ_ATTRIBUTES: u32 = 0x80;
const WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;
const READ_ACL: u32 = 0x2_0000;
/// `WRITE_ACL` and `WRITE_OWNER`.
const CHANGE: u32 = 0x4_0000 | 0x8_0000;
const SYNCHRONIZE: u32 = 0x10_0000;

/// The bits of each right, of a directory or of a file.
const fn bits(directory: bool) -> [(Right, u32); 7] {
    let (read, write, list, add) = if directory {
        (READ_NAMED, WRITE_NAMED, READ, WRITE)
    } else {
        // Nobody asks for `list` and `add` of a file.
        (READ, WRITE, 0, 0)
    };
    [
        (Right::Read, read),
        (Right::Write, write),
        (Right::List, list),
        (Right::Add, add),
        (Right::Pass, EXECUTE),
        (Right::Delete, DELETE),
        (Right::ChangeRights, CHANGE),
    ]
}

fn mask_of(rights: Rights, directory: bool) -> u32 {
    let has = bits(directory).into_iter().filter(|(r, _)| rights.has(*r));
    has.fold(0, |mask, (_, bit)| mask | bit)
}

/// The rights that a mask names. Bits that only a part of a right are for are not kept.
fn rights_of(mask: u32, allow: bool, directory: bool) -> Result<Rights, Unfit> {
    let mut rights = Vec::new();
    let mut left = mask;
    for (right, bit) in bits(directory) {
        if bit == 0 || mask & bit == 0 {
            continue;
        }
        if mask & bit != bit {
            return Err(Unfit::NotKept);
        }
        rights.push(right);
        left &= !bit;
    }
    let rights = Rights::of(&rights);
    // Whoever may read it, or change its list, sees these; whoever may write sets the times.
    let goes_along = |bit| match bit {
        READ_ATTRIBUTES | READ_ACL => rights.has(Right::Read) && rights.has(Right::ChangeRights),
        WRITE_ATTRIBUTES => rights.has(Right::Write),
        SYNCHRONIZE => true,
        READ_NAMED | WRITE_NAMED => !directory,
        _ => false,
    };
    let kept = (0..32).map(|n| 1 << n).filter(|bit| left & bit != 0);
    // To leave out what is allowed gives less than was asked for, and so does no harm.
    if allow || kept.into_iter().all(goes_along) {
        Ok(rights)
    } else {
        Err(Unfit::NotKept)
    }
}

/// `NAME@ISSUER`. The first `@` ends the name, in which it is `%40`.
fn named(issuer: &str, name: &str) -> String {
    let name = kiseki_control::rights_text::escaped(name).replace('@', "%40");
    let mut out = String::with_capacity(name.len() + issuer.len() + 1);
    let _ = write!(out, "{name}@{issuer}");
    out
}

/// Who an entry, a file's owner or its group is for, as `NFSv4` has it.
pub(crate) fn name_of(who: &Who) -> String {
    match who {
        // With an identity, and also without.
        Who::Every => "AUTHENTICATED@".to_owned(),
        Who::Anyone => "EVERYONE@".to_owned(),
        Who::Identity { issuer, subject } => named(issuer, subject),
        Who::Group { issuer, name } => named(issuer, name),
    }
}

/// The issuer and the name in [`name_of`].
pub(crate) fn read_name(who: &str) -> Result<(String, String), Unfit> {
    let (name, issuer) = who.split_once('@').ok_or(Unfit::BadOwner)?;
    let name = kiseki_control::rights_text::unescaped(name).ok_or(Unfit::BadOwner)?;
    let issuer = issuer.to_owned();
    // Of whichever kind they are.
    let who = Who::Group { issuer, name };
    match (named_fault(&who), who) {
        (None, Who::Group { issuer, name }) => Ok((issuer, name)),
        _ => Err(Unfit::BadOwner),
    }
}

/// The ACL that shows `list`.
pub(crate) fn acl_of(list: &[Entry], directory: bool) -> Vec<Ace> {
    let mut acl = Vec::with_capacity(list.len());
    for entry in list {
        let group = matches!(entry.who, Who::Group { .. });
        let mut push = |flags, of_directory| {
            let mut mask = mask_of(entry.rights, of_directory);
            if entry.rights.is_empty() {
                // It only says which group the thing is of. An ACE names something.
                mask = READ_ATTRIBUTES;
            }
            if mask != 0 {
                acl.push(Ace {
                    kind: if entry.allow { ALLOW } else { DENY },
                    flags: flags | if group { GROUP } else { 0 },
                    mask,
                    who: name_of(&entry.who),
                });
            }
        };
        let to = entry.applies_to;
        if !directory {
            if to.itself {
                push(0, false);
            }
            continue;
        }
        match (to.itself, to.directories) {
            (true, true) => push(DIRECTORY_INHERIT, true),
            (true, false) => push(0, true),
            (false, true) => push(DIRECTORY_INHERIT | INHERIT_ONLY, true),
            (false, false) => {}
        }
        if to.files {
            push(FILE_INHERIT | INHERIT_ONLY, false);
        }
    }
    acl
}

/// The rights list that an ACL asks for. `owner` and `group` are those of the thing now, for
/// `OWNER@` and `GROUP@`.
pub(crate) fn list_of(
    acl: &[Ace],
    directory: bool,
    (owner, group): (Option<&Who>, Option<&Who>),
) -> Result<Vec<Entry>, Unfit> {
    let mut list = Vec::with_capacity(acl.len());
    for ace in acl {
        if ace.kind > DENY {
            return Err(Unfit::NotKept);
        }
        let allow = ace.kind == ALLOW;
        let inherits = ace.flags & (FILE_INHERIT | DIRECTORY_INHERIT) != 0;
        let only = ace.flags & INHERIT_ONLY != 0;
        if ace.flags & !(FILE_INHERIT | DIRECTORY_INHERIT | INHERIT_ONLY | GROUP | INHERITED) != 0 {
            return Err(Unfit::NotKept);
        }
        if (inherits && !directory) || (only && !inherits) {
            return Err(Unfit::Invalid);
        }
        let who = match ace.who.as_str() {
            "EVERYONE@" => Who::Anyone,
            "AUTHENTICATED@" => Who::Every,
            // Of what is made below it they would be other people.
            "OWNER@" | "GROUP@" if inherits => return Err(Unfit::NotKept),
            "OWNER@" => owner.cloned().ok_or(Unfit::NotKept)?,
            "GROUP@" => group.cloned().ok_or(Unfit::NotKept)?,
            "ANONYMOUS@" | "INTERACTIVE@" | "NETWORK@" | "DIALUP@" | "BATCH@" | "SERVICE@" => {
                return Err(Unfit::NotKept)
            }
            who => {
                let (issuer, name) = read_name(who)?;
                if ace.flags & GROUP != 0 {
                    Who::Group { issuer, name }
                } else {
                    let subject = name;
                    Who::Identity { issuer, subject }
                }
            }
        };
        let mut push = |applies_to: AppliesTo, of_directory| {
            let rights = rights_of(ace.mask, allow, of_directory)?;
            let entry = Entry {
                who: who.clone(),
                allow,
                rights,
                applies_to,
            };
            // Without a right it says at most which group the thing is of, and then it is of
            // that one already.
            let marks = allow && applies_to == AppliesTo::ITSELF && Some(&entry.who) == group;
            let says = !rights.is_empty() || marks;
            if says {
                if entry_fault(&entry).is_some() {
                    return Err(Unfit::BadOwner);
                }
                list.push(entry);
            }
            Ok(())
        };
        let directories = ace.flags & DIRECTORY_INHERIT != 0;
        if !only || directories {
            let to = AppliesTo {
                itself: !only,
                files: false,
                directories,
            };
            push(to, directory)?;
        }
        if ace.flags & FILE_INHERIT != 0 {
            let to = AppliesTo {
                itself: false,
                files: true,
                directories: false,
            };
            push(to, false)?;
        }
    }
    if list.iter().all(|entry| entry.rights.is_empty()) {
        // It would let nobody do anything, which a list says in words.
        return Err(Unfit::Invalid);
    }
    Ok(list)
}

#[cfg(test)]
mod tests;
