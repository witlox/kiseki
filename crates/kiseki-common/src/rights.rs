//! Identities, rights lists and policies inside a tenant, and the one
//! decision over them (`I-Acc1`, `I-Acc4`; ADR-059 D1, D5, D9).
//!
//! The decision is [`granted`]. What a list or a policy says is folded from
//! the proven steps of [`crate::rights_kernel`].
//!
//! Lists and policies are stored. What is not understood when one is read is an
//! error and never left out: it could be an entry that denies.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::OrgId;
use crate::rights_kernel::{entry_applies, list_step, policy_says, right_granted};

/// Whom the tenant's own identity provider stated. Kiseki keeps no
/// identities: this lives as long as the request or its session.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// The provider that vouched.
    pub issuer: String,
    /// The person, job or service, as the provider names it.
    pub subject: String,
    /// Groups, by the provider's names. They belong to `issuer`.
    pub groups: Vec<String>,
}

/// Identities are tenant data (`I-Acc8`), so they do not print themselves.
impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Identity(<sealed>)")
    }
}

/// Who asks. It cannot be read from anywhere: a listener makes it, from the
/// credential that it has checked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[must_use = "whoever asks has to be asked about"]
pub struct Requester {
    tenant: OrgId,
    identity: Option<Arc<Identity>>,
    tenant_admin: bool,
}

impl Requester {
    /// The credential names `tenant` and nobody in it.
    pub const fn unidentified(tenant: OrgId) -> Self {
        Self {
            tenant,
            identity: None,
            tenant_admin: false,
        }
    }

    /// A provider of `tenant` vouched for `identity`.
    pub fn identified(tenant: OrgId, identity: Identity) -> Self {
        Self {
            tenant,
            identity: Some(Arc::new(identity)),
            tenant_admin: false,
        }
    }

    /// The request showed the certificate of the tenant's admin (`I-Auth6`),
    /// who is `identity` in lists.
    pub fn tenant_admin(tenant: OrgId, identity: Identity) -> Self {
        Self {
            tenant,
            identity: Some(Arc::new(identity)),
            tenant_admin: true,
        }
    }

    /// Whose request it is. Nothing of another tenant is there for it (I-T1).
    #[must_use]
    pub const fn tenant(&self) -> OrgId {
        self.tenant
    }

    /// Whom the provider vouched for.
    #[must_use]
    pub fn identity(&self) -> Option<&Identity> {
        self.identity.as_deref()
    }
}

/// What may be done with a file or directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Right {
    /// Read content.
    Read = 1 << 0,
    /// Write content, times and size.
    Write = 1 << 1,
    /// Remove the object, or take it to another name.
    Delete = 1 << 2,
    /// See the names in a directory.
    List = 1 << 3,
    /// Make something new in a directory.
    Add = 1 << 4,
    /// Reach what is below a directory.
    Pass = 1 << 5,
    /// Change the list itself.
    ChangeRights = 1 << 6,
}

/// A set of [`Right`]s.
///
/// A new right needs a new version of what is stored: an entry that denies all
/// seven does not speak of an eighth.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Rights(u8);

impl Rights {
    /// All seven.
    pub const ALL: Self = Self(0x7f);

    /// The set of these.
    #[must_use]
    pub fn of(rights: &[Right]) -> Self {
        Self(rights.iter().fold(0, |set, r| set | *r as u8))
    }

    /// Whether `right` is among them.
    #[must_use]
    pub const fn has(self, right: Right) -> bool {
        self.0 & right as u8 != 0
    }
}

impl TryFrom<u8> for Rights {
    type Error = &'static str;

    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        if bits & !Self::ALL.0 == 0 {
            Ok(Self(bits))
        } else {
            Err("a right that this version does not know")
        }
    }
}

impl From<Rights> for u8 {
    fn from(rights: Rights) -> Self {
        rights.0
    }
}

/// Whom an entry of a list or a statement of a policy is for.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Who {
    /// One identity.
    Identity {
        /// The provider that names it.
        issuer: String,
        /// Its name there.
        subject: String,
    },
    /// All of one group.
    Group {
        /// The provider that names it.
        issuer: String,
        /// Its name there.
        name: String,
    },
    /// Every identity of the tenant.
    Every,
    /// Everybody with a credential of the tenant, with an identity or without.
    Anyone,
}

/// See [`Identity`]'s.
impl std::fmt::Debug for Who {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Identity { .. } => "Identity(<sealed>)",
            Self::Group { .. } => "Group(<sealed>)",
            Self::Every => "Every",
            Self::Anyone => "Anyone",
        })
    }
}

impl Who {
    fn names(&self, requester: &Identity) -> bool {
        match self {
            Self::Identity { issuer, subject } => {
                *issuer == requester.issuer && *subject == requester.subject
            }
            Self::Group { issuer, name } => {
                *issuer == requester.issuer && requester.groups.contains(name)
            }
            Self::Every | Self::Anyone => true,
        }
    }

    fn applies(&self, requester: &Requester, allow: bool, has_right: bool) -> bool {
        let identity = requester.identity();
        entry_applies(
            identity.is_some(),
            matches!(self, Self::Anyone),
            identity.is_some_and(|i| self.names(i)),
            allow,
            has_right,
        )
    }
}

/// What an entry of a directory's list, or of the namespace's, is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliesTo {
    /// What has the list.
    pub itself: bool,
    /// Files that are made below it.
    pub files: bool,
    /// Directories that are made below it.
    pub directories: bool,
}

impl AppliesTo {
    /// What has the list, and nothing below.
    pub const ITSELF: Self = Self {
        itself: true,
        files: false,
        directories: false,
    };
}

/// One entry of a rights list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Whom it is for.
    pub who: Who,
    /// Whether it allows or denies.
    pub allow: bool,
    /// What it allows or denies.
    pub rights: Rights,
    /// Of what.
    pub applies_to: AppliesTo,
}

/// What `list` says of `right` on the thing that has it: the first entry that
/// applies decides, and without one the answer is no.
fn list_allows(list: &[Entry], requester: &Requester, right: Right) -> bool {
    list.iter().rev().fold(false, |rest, e| {
        let here = e.applies_to.itself && e.rights.has(right);
        list_step(e.who.applies(requester, e.allow, here), e.allow, rest)
    })
}

/// Which names a statement of a policy speaks of. A directory's name ends with
/// a slash, and the empty name is the namespace's root.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Names {
    /// This one.
    Exactly(String),
    /// All that start with this.
    StartingWith(String),
}

/// Names are sealed (`I-L7`).
impl std::fmt::Debug for Names {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Names(<sealed>)")
    }
}

impl Names {
    fn has(&self, name: &str) -> bool {
        match self {
            Self::Exactly(n) => n == name,
            Self::StartingWith(p) => name.starts_with(p.as_str()),
        }
    }
}

/// One statement of a policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    /// Whom it is for: any of these.
    pub who: Vec<Who>,
    /// Whether it allows or denies.
    pub allow: bool,
    /// What it allows or denies.
    pub rights: Rights,
    /// On which names: any of these.
    pub names: Vec<Names>,
}

/// What a namespace's policy says. It only narrows what the lists give.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The statements, in no order that matters.
    pub statements: Vec<Statement>,
}

impl Policy {
    fn allows(&self, requester: &Requester, right: Right, name: &str) -> bool {
        let some = |allow: bool| {
            self.statements.iter().any(|s| {
                let here = s.rights.has(right) && s.names.iter().any(|n| n.has(name));
                s.allow == allow && s.who.iter().any(|w| w.applies(requester, allow, here))
            })
        };
        policy_says(some(true), some(false))
    }
}

/// What the control plane holds of a namespace's rights. List and policy are
/// one thing, so that nobody can have the one and take the other, which they
/// could not read, for none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceRights {
    /// Its own list, which stands above every directory.
    pub list: Vec<Entry>,
    /// Its policy. `None`: it has none, and nothing is narrowed.
    pub policy: Option<Policy>,
}

impl NamespaceRights {
    /// Whether the policy lets it be. Whether a directory lets somebody pass, it
    /// is not asked: that is about ways, and it knows the name at their end.
    fn policy_allows(&self, requester: &Requester, right: Right, name: &str) -> bool {
        match &self.policy {
            None => true,
            Some(policy) => right == Right::Pass || policy.allows(requester, right, name),
        }
    }
}

/// What a right is needed on.
#[derive(Clone, Copy, Debug)]
pub enum Place<'a> {
    /// The namespace itself.
    Namespace,
    /// A file or directory in it.
    In {
        /// Its own list.
        list: &'a [Entry],
        /// The lists of the directories above it, in any order. The namespace's
        /// is not among them and need not be: it is asked in every case.
        directories: &'a [&'a [Entry]],
    },
}

/// Whether `requester` has `right` on `place` (D18 of the theorem). `name` is
/// the one that a policy is asked about (ADR-059 D6).
#[must_use]
pub fn granted(
    requester: &Requester,
    right: Right,
    place: Place<'_>,
    namespace: &NamespaceRights,
    name: &str,
) -> bool {
    let passes = |list: &[Entry]| list_allows(list, requester, Right::Pass);
    let (list, reached) = match place {
        Place::Namespace => (namespace.list.as_slice(), true),
        Place::In { list, directories } => (
            list,
            passes(&namespace.list) && directories.iter().all(|l| passes(l)),
        ),
    };
    right_granted(
        right == Right::ChangeRights && requester.tenant_admin,
        list_allows(list, requester, right),
        // Who makes something in a directory uses a name below it.
        reached && (right != Right::Add || passes(list)),
        namespace.policy.is_some(),
        namespace.policy_allows(requester, right, name),
    )
}

#[cfg(test)]
mod tests;
