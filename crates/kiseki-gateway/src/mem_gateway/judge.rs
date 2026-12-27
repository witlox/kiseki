//! Whether a request may do what it asks for (`I-Acc2`, `I-Acc3`, `I-Acc5`;
//! ADR-059 D6). What a right is and who has one, [`granted`] says; this says which
//! rights an operation needs, and on what.

use kiseki_common::rights::{granted, inherited, Entry, NamespaceRights, Place, Requester, Right};
use kiseki_composition::look::{Look, There};

/// What a request wants of a name: the rows of D6's table that are about one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wants {
    /// The content.
    Read,
    /// That it is there, its size, its times.
    Attributes,
    /// The names in it. Nobody needs to have made a directory of that name: S3
    /// lists what begins with it.
    Names,
    /// To store content under the name, whatever has it now: a PUT.
    Store,
    /// To store content in the file that has the name, or to set its times.
    Write,
    /// To make a file or a link where nothing is. The change itself has to be
    /// refused if something is there: this does not ask for `write` on it.
    Create,
    /// To make a directory where nothing is, as [`Wants::Create`]. `over_names`:
    /// something is below the name already, and the new directory will decide who
    /// reaches it.
    CreateDirectory {
        /// See above.
        over_names: bool,
    },
    /// To remove it.
    Remove,
    /// To take it to another name. The other half is [`Wants::TakeName`].
    GiveName,
    /// To get the name for something that has another one, in place of what has it.
    TakeName {
        /// What gets the name is a directory.
        directory: bool,
        /// As for [`Wants::CreateDirectory`].
        over_names: bool,
    },
    /// To see its rights list.
    SeeRights,
    /// To change its rights list, owner or mode.
    ChangeRights,
}

impl Wants {
    /// Whether it needs nothing to be there. Then a hidden name and a free one are
    /// refused alike (`I-Acc5`: for a PUT it is 403).
    fn makes(self) -> bool {
        match self {
            Self::Store | Self::Create | Self::CreateDirectory { .. } | Self::TakeName { .. } => {
                true
            }
            Self::Read
            | Self::Attributes
            | Self::Names
            | Self::Write
            | Self::Remove
            | Self::GiveName
            | Self::SeeRights
            | Self::ChangeRights => false,
        }
    }
}

/// The answer (`I-Acc5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It may.
    Yes,
    /// It may not, and is told so.
    Refused,
    /// Nothing is there, or the requester may not know that something is. It is
    /// told the same in both cases: what this surface answers for a missing name.
    NotThere,
}

/// A thing on the way to a name, or the name itself.
struct Thing {
    /// As a policy knows it: a directory's ends with a slash, the root's is empty.
    name: String,
    directory: bool,
    /// The entries that count for it.
    list: Vec<Entry>,
}

impl Thing {
    /// A row from before there were lists has what it would inherit now (D5).
    fn of(name: &str, there: &There, above: &[Entry]) -> Self {
        let directory = there.object.node.is_directory();
        let list = there.list.clone();
        Self {
            name: if directory {
                format!("{name}/")
            } else {
                name.to_owned()
            },
            directory,
            list: list.unwrap_or_else(|| inherited(above, directory)),
        }
    }
}

/// The directory that `thing` is in, as a policy knows it: by the names alone,
/// whether somebody made one or not.
fn directory_of(thing: &Thing) -> &str {
    let name = if thing.directory {
        thing.name.strip_suffix('/').unwrap_or(&thing.name)
    } else {
        // The slash that a key ends in belongs to the directory.
        &thing.name
    };
    name.rfind('/').map_or("", |at| &name[..=at])
}

/// One request's view of a name and of what is above it.
pub struct Judge<'a> {
    who: &'a Requester,
    namespace: &'a NamespaceRights,
    name: &'a str,
    /// From the top. The namespace's root is not among them.
    directories: Vec<Thing>,
    /// `None`: nothing has the name. For the root, whose name is empty, it is the
    /// namespace itself.
    there: Option<Thing>,
}

impl<'a> Judge<'a> {
    /// Whether `who` may do something with the name that `look` is at. The look is
    /// at the namespace whose rights these are, with `NamespaceNow::judged_by` as
    /// what it has to have seen.
    #[must_use]
    pub fn new(who: &'a Requester, namespace: &'a NamespaceRights, look: &'a Look) -> Self {
        let mut directories: Vec<Thing> = Vec::with_capacity(look.directories.len());
        for (name, there) in &look.directories {
            let above = directories.last().map_or(&namespace.list, |d| &d.list);
            directories.push(Thing::of(name, there, above));
        }
        let above = directories.last().map_or(&namespace.list, |d| &d.list);
        let there = if look.name.is_empty() {
            Some(Thing {
                name: String::new(),
                directory: true,
                list: namespace.list.clone(),
            })
        } else {
            let there = look.there.as_ref();
            there.map(|there| Thing::of(&look.name, there, above))
        };
        Self {
            who,
            namespace,
            name: &look.name,
            directories,
            there,
        }
    }

    /// The list that counts for what has the name, if something has: its own, or
    /// what it would inherit if it is from before there were lists.
    #[must_use]
    pub fn list(&self) -> Option<&[Entry]> {
        self.there.as_ref().map(|there| there.list.as_slice())
    }

    /// The list that counts for the nearest directory above the name.
    #[must_use]
    pub fn list_above(&self) -> &[Entry] {
        let nearest = self.directories.last();
        nearest.map_or(&self.namespace.list, |d| &d.list)
    }

    /// Whether the requester has `right` on `list`, which is below the first `depth`
    /// directories. A policy is asked about `name`.
    fn has(&self, right: Right, list: &[Entry], depth: usize, name: &str) -> bool {
        let above: Vec<&[Entry]> = self.directories[..depth]
            .iter()
            .map(|d| d.list.as_slice())
            .collect();
        let place = Place::In {
            list,
            directories: &above,
        };
        granted(self.who, right, place, self.namespace, name)
    }

    /// Whether the requester has `right` on the nearest directory above what is
    /// below the first `depth` ones. That directory itself need not let them
    /// through.
    fn has_above(&self, right: Right, depth: usize, name: &str) -> bool {
        match depth.checked_sub(1) {
            Some(above) => self.has(right, &self.directories[above].list, above, name),
            None => granted(self.who, right, Place::Namespace, self.namespace, name),
        }
    }

    /// Whether the requester has `right` on what has the name.
    fn has_it(&self, right: Right) -> bool {
        match &self.there {
            None => false,
            Some(_) if self.name.is_empty() => self.has_above(right, 0, ""),
            Some(there) => self.has(right, &there.list, self.directories.len(), &there.name),
        }
    }

    /// Whether the requester may know that `thing` is there.
    fn may_know(&self, thing: &Thing, depth: usize) -> bool {
        self.has(Right::Read, &thing.list, depth, &thing.name)
            || self.has_above(Right::List, depth, directory_of(thing))
            || (thing.directory && self.has(Right::Pass, &thing.list, depth, &thing.name))
    }

    /// The refusal by `thing`, which is below the first `depth` directories.
    fn no(&self, thing: &Thing, depth: usize) -> Verdict {
        if self.may_know(thing, depth) {
            Verdict::Refused
        } else {
            Verdict::NotThere
        }
    }

    /// What refuses to let the requester through to the name, the topmost first:
    /// it alone is what the answer may tell of. The root is not above itself.
    fn shut(&self) -> Option<Verdict> {
        if self.name.is_empty() {
            return None;
        }
        if !self.has_above(Right::Pass, 0, "") {
            // That the namespace is there is no secret in its tenant.
            return Some(Verdict::Refused);
        }
        let mut above = self.directories.iter().enumerate();
        let shut = above.find(|(depth, d)| !self.has(Right::Pass, &d.list, *depth, &d.name));
        shut.map(|(depth, d)| self.no(d, depth))
    }

    /// Whether the requester may do it, given a way to the name.
    fn may(&self, wants: Wants) -> bool {
        let depth = self.directories.len();
        let above = |right, name: &str| self.has_above(right, depth, name);
        let directory = format!("{}/", self.name);
        let add_directory = |over_names: bool| {
            above(Right::Add, &directory) && (!over_names || above(Right::ChangeRights, &directory))
        };
        match wants {
            Wants::Read => self.has_it(Right::Read),
            Wants::Attributes if self.name.is_empty() => {
                self.has_it(Right::Read) || self.has_it(Right::Pass)
            }
            Wants::Attributes => {
                let there = self.there.as_ref();
                there.is_some_and(|there| self.may_know(there, depth))
            }
            Wants::Names => match &self.there {
                Some(there) if there.directory => self.has_it(Right::List),
                _ => above(Right::List, &directory),
            },
            Wants::Store if self.there.is_none() => above(Right::Add, self.name),
            Wants::Store | Wants::Write => self.has_it(Right::Write),
            Wants::Create => above(Right::Add, self.name),
            Wants::CreateDirectory { over_names } => add_directory(over_names),
            Wants::Remove => self.has_it(Right::Delete),
            // Or a policy that lets nobody read here is passed by taking things
            // out. A list goes with the file.
            Wants::GiveName => {
                let read = |there: &Thing| {
                    let policy = self.namespace;
                    policy.policy_allows(self.who, Right::Read, &there.name)
                };
                self.has_it(Right::Delete) && self.there.as_ref().is_some_and(read)
            }
            Wants::TakeName {
                directory,
                over_names,
            } => {
                let free = self.there.is_none() || self.has_it(Right::Delete);
                free && if directory {
                    add_directory(over_names)
                } else {
                    above(Right::Add, self.name)
                }
            }
            Wants::SeeRights => self.has_it(Right::Read) || self.has_it(Right::ChangeRights),
            Wants::ChangeRights => self.has_it(Right::ChangeRights),
        }
    }

    fn judged(&self, wants: Wants) -> Verdict {
        let by_office =
            self.who.is_tenant_admin() && matches!(wants, Wants::SeeRights | Wants::ChangeRights);
        if let Some(shut) = self.shut().filter(|_| !by_office) {
            return shut;
        }
        if self.may(wants) {
            return Verdict::Yes;
        }
        match &self.there {
            _ if self.name.is_empty() => Verdict::Refused,
            Some(there) => self.no(there, self.directories.len()),
            None => Verdict::NotThere,
        }
    }

    /// The answer to whoever wants this of the name.
    ///
    /// Who makes something in a directory that they reach by a handle has to be
    /// asked about the directory first ([`Wants::Attributes`]): here a directory
    /// that is hidden from them is a refusal, as it is for a PUT.
    #[must_use]
    pub fn says(&self, wants: Wants) -> Verdict {
        match self.judged(wants) {
            Verdict::NotThere if wants.makes() => Verdict::Refused,
            verdict => verdict,
        }
    }
}

#[cfg(test)]
mod tests;
