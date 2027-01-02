//! Organizations (ADR-025, amendment of 2027-01-02): what a cluster admin calls a tenant, and the
//! compliance tags that the tenant starts with (`I-K9`). The server implements this over the
//! control-plane Raft. A tenant works without a record: its certificate says who it is.

use std::collections::HashMap;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::tenancy::ComplianceTag;
use serde::{Deserialize, Serialize};
use tonic::Status;

/// How many organizations the cluster keeps. Every node judges this when it applies an entry, so
/// to change it is an upgrade of all nodes. The same holds for [`MAX_NAME_BYTES`].
pub const MAX_ORGANIZATIONS: usize = 4096;

/// How long a name may be.
pub const MAX_NAME_BYTES: usize = 128;

/// How many namespaces one answer lists.
pub const LISTED_AT_ONCE: usize = 10_000;

/// What a cluster admin calls a tenant. It is in the control plane's state and in the answers to
/// a cluster admin and to the tenant's own, and nowhere else: not in a log, an error or a record.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrganizationName(String);

impl std::fmt::Debug for OrganizationName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OrganizationName(..)")
    }
}

/// Controls, and what changes how the text around it looks or has no width: two names must not
/// look the same in a list.
fn is_unseen(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

impl OrganizationName {
    /// Any text: [`Self::problem`] says whether it may be one. An entry of the log must always
    /// decode, also one that this version refuses.
    #[must_use]
    pub const fn new(name: String) -> Self {
        Self(name)
    }

    /// Why it may not be a name. It does not repeat it.
    #[must_use]
    pub fn problem(&self) -> Option<&'static str> {
        let name = &self.0;
        if name.is_empty() || name.len() > MAX_NAME_BYTES {
            Some("the name of an organization has 1 to 128 bytes")
        } else if name.chars().any(is_unseen) {
            Some("the name of an organization has no control character and nothing unseen in it")
        } else if name.trim() != name {
            Some("the name of an organization neither begins nor ends with a space")
        } else {
            None
        }
    }

    /// For an answer to who may see it.
    #[must_use]
    pub fn shown(&self) -> &str {
        &self.0
    }
}

/// A tenant that has a record, or tags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Organization {
    /// The tenant.
    pub tenant: OrgId,
    /// `None`: it has tags that a version without records kept, and no record.
    pub name: Option<OrganizationName>,
    /// What applies to all that it has.
    pub tags: Vec<ComplianceTag>,
}

/// A namespace, as its tenant or a cluster admin sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// Which.
    pub id: NamespaceId,
    /// How many shards it has.
    pub shards: u32,
    /// Its own. Those of the tenant apply to it too.
    pub tags: Vec<ComplianceTag>,
}

/// Where they are kept.
#[tonic::async_trait]
pub trait Organizations: Send + Sync {
    /// Whether this node can make one now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane. `UNAVAILABLE`: nobody does.
    async fn ready(&self) -> Result<(), Status>;

    /// Make one, with its tags.
    ///
    /// # Errors
    /// `ALREADY_EXISTS`: another one has the name. `FAILED_PRECONDITION`: it is refused for
    /// another reason. `UNAVAILABLE`: it is not known whether it was made.
    async fn create(
        &self,
        tenant: OrgId,
        name: OrganizationName,
        tags: Vec<ComplianceTag>,
    ) -> Result<(), Status>;

    /// All that were there when this was asked, by id.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn list(&self) -> Result<Vec<Organization>, Status>;

    /// What there is of `tenant`.
    ///
    /// # Errors
    /// As [`Self::list`].
    async fn get(&self, tenant: OrgId) -> Result<Option<Organization>, Status>;

    /// The namespaces of `tenant` after `after`, by id.
    ///
    /// # Errors
    /// As [`Self::list`].
    async fn namespaces(
        &self,
        tenant: OrgId,
        after: Option<NamespaceId>,
    ) -> Result<Vec<Listed>, Status>;

    /// What those namespaces of `tenant` are called that its own people made. Without those
    /// whose names cannot be read now, or not any more.
    async fn names(&self, tenant: OrgId) -> HashMap<NamespaceId, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_a_short_line_of_text() {
        let problem = |name: &str| OrganizationName::new(name.to_owned()).problem();
        let longest = "x".repeat(MAX_NAME_BYTES);
        for name in ["a", "Lab 3, Zürich", &longest] {
            assert_eq!(problem(name), None, "{name}");
        }
        // 65 letters of two bytes each.
        let too_long = "é".repeat(65);
        for name in [
            "",
            " a",
            "a ",
            "a\n",
            "a\u{7f}b",
            "a\u{a0}",
            "a\u{200b}b",
            "a\u{202e}b",
            &too_long,
        ] {
            let why = problem(name).expect(name);
            assert!(name.len() < 4 || !why.contains(name), "{why}");
        }
    }

    #[test]
    fn whoever_prints_one_does_not_print_its_name() {
        let organization = Organization {
            tenant: OrgId(uuid::Uuid::from_u128(7)),
            name: Some(OrganizationName::new("marker".into())),
            tags: Vec::new(),
        };
        assert!(!format!("{organization:?}").contains("marker"));
    }
}
