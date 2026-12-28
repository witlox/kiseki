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
    /// Its groups. They belong to `issuer`.
    pub groups: Groups,
}

/// What a credential says of the groups of whom it names.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Groups {
    /// All of them, by the provider's names.
    Known(Vec<String>),
    /// Nothing, as a Kerberos ticket. To take that for "in none" would let them out of
    /// every entry that denies something to a group.
    Unknown,
}

impl std::fmt::Debug for Groups {
    /// See [`Identity`]'s.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Known(_) => "Known(<sealed>)",
            Self::Unknown => "Unknown",
        })
    }
}

impl Groups {
    /// Whether an entry that allows (or denies) something to the group `name` is for
    /// them. Whose groups nobody knows cannot show that they are allowed it, nor that
    /// they are not denied it (`I-Acc4`).
    #[must_use]
    pub fn count_for(&self, name: &String, allow: bool) -> bool {
        match self {
            Self::Known(groups) => groups.contains(name),
            Self::Unknown => !allow,
        }
    }

    /// Those that the credential says, and whether it says any.
    #[must_use]
    pub fn said(&self) -> Option<&[String]> {
        match self {
            Self::Known(groups) => Some(groups),
            Self::Unknown => None,
        }
    }
}

impl From<Vec<String>> for Groups {
    fn from(groups: Vec<String>) -> Self {
        Self::Known(groups)
    }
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
    /// The server itself. Nothing that comes in from outside is.
    cluster: bool,
}

/// See [`Requester::whose`]. Not for judging: it leaves the groups out. It has no
/// `Debug`, which would name somebody (`I-Acc8`).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Whose(OrgId, Option<(String, String)>);

impl Requester {
    /// The credential names `tenant` and nobody in it.
    pub const fn unidentified(tenant: OrgId) -> Self {
        Self {
            tenant,
            identity: None,
            tenant_admin: false,
            cluster: false,
        }
    }

    /// A provider of `tenant` vouched for `identity`.
    pub fn identified(tenant: OrgId, identity: Identity) -> Self {
        Self {
            tenant,
            identity: Some(Arc::new(identity)),
            tenant_admin: false,
            cluster: false,
        }
    }

    /// The request showed the certificate of the tenant's admin (`I-Auth6`),
    /// who is `identity` in lists.
    pub fn tenant_admin(tenant: OrgId, identity: Identity) -> Self {
        Self {
            tenant,
            identity: Some(Arc::new(identity)),
            tenant_admin: true,
            cluster: false,
        }
    }

    /// The server, for what the cluster keeps for itself: see [`OrgId::CLUSTER`].
    pub const fn cluster() -> Self {
        Self {
            tenant: OrgId::CLUSTER,
            identity: None,
            tenant_admin: false,
            cluster: true,
        }
    }

    /// Whether it is the server's own ([`Self::cluster`]).
    #[must_use]
    pub const fn is_cluster(&self) -> bool {
        self.cluster
    }

    /// Whose request it is. Nothing of another tenant is there for it (I-T1).
    #[must_use]
    pub const fn tenant(&self) -> OrgId {
        self.tenant
    }

    /// Whether it may see and change every rights list of the tenant, and nothing
    /// else, by office (`I-Acc10`).
    #[must_use]
    pub const fn is_tenant_admin(&self) -> bool {
        self.tenant_admin
    }

    /// Whether `other` is a request of the same one: of the same identity, whatever
    /// groups the provider names today, or neither has one.
    #[must_use]
    pub fn is_who(&self, other: &Self) -> bool {
        let same = match (&self.identity, &other.identity) {
            (Some(a), Some(b)) => a.issuer == b.issuer && a.subject == b.subject,
            (None, None) => true,
            _ => false,
        };
        self.tenant == other.tenant && same
    }

    /// What tells it from every other one, as [`Self::is_who`] does: to remember
    /// something of it.
    #[must_use]
    pub fn whose(&self) -> Whose {
        let named = |who: &Arc<Identity>| (who.issuer.clone(), who.subject.clone());
        Whose(self.tenant, self.identity.as_ref().map(named))
    }

    /// Whom the list of a thing that this one makes names. A tenant's admin makes things
    /// by office, and has no right to them (`I-Acc10`).
    #[must_use]
    pub fn maker(&self) -> Option<&Identity> {
        self.identity().filter(|_| !self.is_tenant_admin())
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

    /// These and `others`.
    #[must_use]
    pub const fn and(self, others: Self) -> Self {
        Self(self.0 | others.0)
    }

    /// Whether `right` is among them.
    #[must_use]
    pub const fn has(self, right: Right) -> bool {
        self.0 & right as u8 != 0
    }

    /// These but `right`.
    #[must_use]
    pub const fn without(self, right: Right) -> Self {
        Self(self.0 & !(right as u8))
    }

    /// These without `others`.
    #[must_use]
    pub const fn but(self, others: Self) -> Self {
        Self(self.0 & !others.0)
    }

    /// Whether there is none.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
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
    /// Whether it means `requester` in an entry that allows, or one that denies.
    fn names(&self, requester: &Identity, allow: bool) -> bool {
        match self {
            Self::Identity { issuer, subject } => {
                *issuer == requester.issuer && *subject == requester.subject
            }
            Self::Group { issuer, name } => {
                *issuer == requester.issuer && requester.groups.count_for(name, allow)
            }
            Self::Every | Self::Anyone => true,
        }
    }

    fn applies(&self, requester: &Requester, allow: bool, has_right: bool) -> bool {
        let identity = requester.identity();
        entry_applies(
            identity.is_some(),
            matches!(self, Self::Anyone),
            identity.is_some_and(|i| self.names(i, allow)),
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

/// The entries that a thing gets from `above`, the list of the nearest directory
/// above it or of the namespace, when it is made (ADR-059 D5).
///
/// What is for files made below goes on through a directory, which it says nothing
/// of itself. Otherwise what denies a directory's files to somebody would end at the
/// first directory in it. A file gets nothing of what is only asked of a directory.
#[must_use]
pub fn inherited(above: &[Entry], directory: bool) -> Vec<Entry> {
    let of_directories = Rights::of(&[Right::List, Right::Add, Right::Pass]);
    let goes = |e: &&Entry| e.applies_to.files || (directory && e.applies_to.directories);
    let of = |e: &Entry| Entry {
        applies_to: if directory {
            AppliesTo {
                itself: e.applies_to.directories,
                ..e.applies_to
            }
        } else {
            AppliesTo::ITSELF
        },
        rights: if directory {
            e.rights
        } else {
            e.rights.but(of_directories)
        },
        ..e.clone()
    };
    let list = above.iter().filter(goes).map(of);
    list.filter(|entry| !entry.rights.is_empty()).collect()
}

/// The list of a thing that `maker` makes where nothing is (ADR-059 D5): the maker's
/// entry, and then what is inherited from `above`. A maker without an identity gets no
/// entry.
///
/// What would be inherited to allow the maker something is left out. Their own entry
/// comes first and gives them everything there is, here and below, so it could never
/// decide. With it, a list would grow with every directory that somebody makes in
/// their own. An entry that denies them something stays: it also decides for a
/// request without an identity (`I-Acc4`).
#[must_use]
pub fn made_by(maker: Option<&Identity>, above: &[Entry], directory: bool) -> Vec<Entry> {
    makers_first(maker, inherited(above, directory), directory)
}

/// The list of a namespace that `maker` makes (ADR-059 D8): the maker's entry, and
/// then what its tenant's settings give a new one. If that is nothing, the namespace is
/// shut until the tenant's admin sets a list. It is stored all the same: one that has
/// none is open where the cluster is for development ([`Source::Development`]).
#[must_use]
pub fn of_new_namespace(maker: Option<&Identity>, beside: Vec<Entry>) -> Vec<Entry> {
    makers_first(maker, beside, true)
}

/// Whether `who` may know that a namespace of its tenant with this list is there, how
/// full it is and where its data servers are (ADR-059 D6). Whoever has an identity
/// may, and the tenant's admin; anybody else if the list speaks of `anyone`.
#[must_use]
pub fn may_see_namespace(who: &Requester, list: &[Entry]) -> bool {
    who.identity().is_some()
        || who.is_tenant_admin()
        || list.iter().any(|entry| entry.who == Who::Anyone)
}

/// `list` behind the entry that gives `maker` everything.
fn makers_first(maker: Option<&Identity>, mut list: Vec<Entry>, directory: bool) -> Vec<Entry> {
    let Some(Identity {
        issuer, subject, ..
    }) = maker
    else {
        return list;
    };
    let who = Who::Identity {
        issuer: issuer.clone(),
        subject: subject.clone(),
    };
    list.retain(|entry| !entry.allow || entry.who != who);
    let (rights, applies_to) = if directory {
        let everywhere = AppliesTo {
            itself: true,
            files: true,
            directories: true,
        };
        (Rights::ALL, everywhere)
    } else {
        let of_a_file = [
            Right::Read,
            Right::Write,
            Right::Delete,
            Right::ChangeRights,
        ];
        (Rights::of(&of_a_file), AppliesTo::ITSELF)
    };
    let makers = Entry {
        who,
        allow: true,
        rights,
        applies_to,
    };
    list.insert(0, makers);
    list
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
    /// The namespace itself: its rights are its own, and to list it is to list any
    /// directory in it, as `s3:ListBucket` has it.
    Namespace,
    /// This one.
    Exactly(String),
    /// All that start with this. The namespace itself has no name that could, so
    /// `bucket/*` does not speak of it, as in S3.
    StartingWith(String),
}

/// Names are sealed (`I-L7`).
impl std::fmt::Debug for Names {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Names(<sealed>)")
    }
}

impl Names {
    /// Whether it speaks of `right` on `name`.
    fn has(&self, right: Right, name: &str) -> bool {
        match self {
            Self::Namespace => {
                right == Right::List || (right == Right::ChangeRights && name.is_empty())
            }
            Self::Exactly(n) => n == name,
            Self::StartingWith(p) => !name.is_empty() && name.starts_with(p.as_str()),
        }
    }

    /// Whether there is a name on which it speaks of one of `rights`.
    #[must_use]
    pub fn can_have(&self, rights: Rights) -> bool {
        match self {
            Self::Namespace => rights.has(Right::List) || rights.has(Right::ChangeRights),
            // What is listed is a directory, and its name ends with a slash.
            Self::Exactly(name) if !name.ends_with('/') => !rights.without(Right::List).is_empty(),
            Self::Exactly(_) | Self::StartingWith(_) => !rights.is_empty(),
        }
    }
}

/// One statement of a policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    /// What whoever wrote it calls it. It decides nothing.
    pub label: Option<String>,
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
    /// As [`Statement::label`].
    pub label: Option<String>,
    /// The statements, in no order that matters.
    pub statements: Vec<Statement>,
}

impl Policy {
    fn allows(&self, requester: &Requester, right: Right, name: &str) -> bool {
        let some = |allow: bool| {
            self.statements.iter().any(|s| {
                let here = s.rights.has(right) && s.names.iter().any(|n| n.has(right, name));
                s.allow == allow && s.who.iter().any(|w| w.applies(requester, allow, here))
            })
        };
        policy_says(some(true), some(false))
    }
}

/// What the control plane holds of a namespace's rights. List and policy are
/// one thing, so that nobody can have the one and take the other, which they
/// could not read, for none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    #[must_use]
    pub fn policy_allows(&self, requester: &Requester, right: Right, name: &str) -> bool {
        match &self.policy {
            None => true,
            Some(policy) => right == Right::Pass || policy.allows(requester, right, name),
        }
    }
}

/// What the control plane holds of a tenant's own (ADR-059 D8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantRights {
    /// Who may make a namespace: whom this gives `add`.
    pub who_makes_namespaces: Vec<Entry>,
    /// What a new namespace's list has beside its creator's entry.
    pub new_namespace: Vec<Entry>,
}

/// Where the rights of a namespace come from (ADR-059 D8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Somebody set them.
    Stored,
    /// The bootstrap tenant of a cluster that is run for development, without
    /// TLS, has no settings: everybody may do everything.
    Development,
    /// The server is one of a single node, which has no control plane to keep a
    /// provider or a list: everybody of the tenant may do everything but change rights.
    OneNode,
    /// Nobody has set any, so nobody has any.
    Nothing,
}

/// What is true of a tenant when a request comes, for namespaces that have no
/// rights of their own.
#[derive(Clone, Copy, Debug)]
pub struct Unset {
    /// It is the bootstrap tenant, over a listener without TLS, and the cluster's
    /// profile is the one for development.
    pub development: bool,
    /// It has settings ([`TenantRights`]).
    pub has_settings: bool,
}

/// The rights that count for a namespace now. They are worked out at each request
/// and never written down, so nothing stays open when the reason has gone.
#[must_use]
pub fn in_force(stored: Option<NamespaceRights>, unset: Unset) -> (NamespaceRights, Source) {
    match stored {
        Some(stored) => (stored, Source::Stored),
        None if unset.development && !unset.has_settings => {
            (open_to_everybody(Rights::ALL), Source::Development)
        }
        None => (NamespaceRights::default(), Source::Nothing),
    }
}

/// The rights that count on a server that keeps none ([`Source::OneNode`]).
#[must_use]
pub fn on_one_node() -> (NamespaceRights, Source) {
    let rights = Rights::ALL.without(Right::ChangeRights);
    (open_to_everybody(rights), Source::OneNode)
}

fn open_to_everybody(rights: Rights) -> NamespaceRights {
    let anyone = Entry {
        who: Who::Anyone,
        allow: true,
        rights,
        applies_to: AppliesTo {
            itself: true,
            files: true,
            directories: true,
        },
    };
    NamespaceRights {
        list: vec![anyone],
        policy: None,
    }
}

/// Whether `requester` may make a namespace in its tenant, which has these
/// `settings`. The tenant's admin always may, by office (`I-Acc10`), and has no
/// right to what is in it.
#[must_use]
pub fn may_make_namespace(
    requester: &Requester,
    settings: Option<&TenantRights>,
    development: bool,
) -> bool {
    requester.tenant_admin
        || settings.map_or(development, |settings| {
            list_allows(&settings.who_makes_namespaces, requester, Right::Add)
        })
}

/// The issuer of the identities that a certificate names (ADR-059 D3).
pub const CERTIFICATE_ISSUER: &str = "certificate";

/// Whether an identity provider can have this issuer: an `https` URL without `?` (`OpenID`
/// Connect Discovery 1.0, §3) and without `#`, which separates issuer and subject where an
/// admin writes them (ADR-059 D2).
#[must_use]
pub fn is_provider_url(issuer: &str) -> bool {
    let host = issuer.strip_prefix("https://");
    let url = host.is_some_and(|host| !host.is_empty() && !host.starts_with('/'));
    url && issuer
        .chars()
        .all(|c| !matches!(c, '#' | '?') && !c.is_whitespace() && !c.is_control())
}

/// Whether a token or a certificate can have this issuer (ADR-059 D2).
fn is_issuer(issuer: &str) -> bool {
    issuer == CERTIFICATE_ISSUER || is_provider_url(issuer)
}

/// As [`entry_fault`], for the list of who may make a namespace. It is asked for
/// `add` on the tenant itself and for nothing else.
#[must_use]
pub fn maker_fault(entry: &Entry) -> Option<&'static str> {
    if entry.applies_to.itself && entry.rights.has(Right::Add) {
        entry_fault(entry)
    } else {
        Some("an entry for who may make a namespace names the right to add, on the thing itself")
    }
}

/// What is wrong with an entry that somebody wants to store, if anything is. It
/// would do nothing, or not what they think.
#[must_use]
pub fn entry_fault(entry: &Entry) -> Option<&'static str> {
    let AppliesTo {
        itself,
        files,
        directories,
    } = entry.applies_to;
    // An entry can say that something is of a group which has no right to it.
    let of_a_group = entry.allow && matches!(entry.who, Who::Group { .. });
    if entry.rights.is_empty() && !(of_a_group && entry.applies_to == AppliesTo::ITSELF) {
        Some("an entry names no right")
    } else if !(itself || files || directories) {
        Some("an entry is for nothing: neither the thing itself nor what is made below it")
    } else {
        named_fault(&entry.who)
    }
}

/// What is wrong with whom an entry or a statement is for, if anything is.
#[must_use]
pub fn named_fault(who: &Who) -> Option<&'static str> {
    let (issuer, name) = match who {
        Who::Identity { issuer, subject } => (issuer, subject),
        Who::Group { issuer, name } => (issuer, name),
        Who::Every | Who::Anyone => return None,
    };
    (name.is_empty() || !is_issuer(issuer)).then_some(
        "an entry names an issuer, which is an https URL without '#', \
         and somebody or a group there",
    )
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
    // Not a tenant: nobody in it could have a right, or give one.
    if requester.tenant() == OrgId::CLUSTER {
        return requester.is_cluster();
    }
    let passes = |list: &[Entry]| list_allows(list, requester, Right::Pass);
    let (list, reached) = match place {
        Place::Namespace => (namespace.list.as_slice(), true),
        Place::In { list, directories } => (
            list,
            passes(&namespace.list) && directories.iter().all(|l| passes(l)),
        ),
    };
    right_granted(
        right == Right::ChangeRights && requester.is_tenant_admin(),
        list_allows(list, requester, right),
        // Who makes something in a directory uses a name below it.
        reached && (right != Right::Add || passes(list)),
        namespace.policy.is_some(),
        namespace.policy_allows(requester, right, name),
    )
}

#[cfg(test)]
mod tests;

pub mod view;
