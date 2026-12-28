//! Requests to force out a dead node although another one is missing
//! (ADR-047 R3-13): a cluster admin asks, a different one answers.

use std::collections::{BTreeMap, BTreeSet};

use kiseki_common::ids::NodeId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) mod admin;

/// How long a request can be answered, and how long an approved one holds.
pub const HOLDS_MS: u64 = 60 * 60 * 1000;

/// The longest reason that is kept.
pub const MAX_REASON: usize = 500;

/// Which other voters of a shard were missing when the request was made.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    /// They answer, and may have lost writes.
    pub unsure: BTreeSet<u64>,
    /// They do not answer.
    pub silent: BTreeSet<u64>,
}

/// What a cluster admin asks for.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ForcedRequest {
    /// The dead node.
    pub node: NodeId,
    /// Why.
    pub reason: String,
    /// Who asks, from the certificate.
    pub proposer: String,
    /// When, by the clock of the control plane's leader.
    pub at_ms: u64,
    /// The shards that need it, and what they lack.
    pub shards: BTreeMap<Uuid, Shown>,
    /// The shards that list the node and that nobody leads, or whose leader did not answer.
    /// They stay as they are.
    pub beyond_help: BTreeSet<Uuid>,
}

/// A second admin's yes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Approved {
    /// Who.
    pub admin: String,
    /// When, as for the request.
    pub at_ms: u64,
}

/// A request that nobody has refused.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ForcedRemoval {
    /// Its number: the index of the entry that made it.
    pub number: u64,
    /// What was asked.
    pub request: ForcedRequest,
    /// The answer, once there is one.
    pub approved: Option<Approved>,
}

impl ForcedRemoval {
    /// Whether it still counts at `now_ms`.
    #[must_use]
    pub fn holds_at(&self, now_ms: u64) -> bool {
        now_ms < self.until_ms()
    }

    /// When it ends.
    #[must_use]
    pub fn until_ms(&self) -> u64 {
        let since = self.approved.as_ref().map(|a| a.at_ms);
        since.unwrap_or(self.request.at_ms).saturating_add(HOLDS_MS)
    }
}

/// The requests, by node: each has one at the most.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ForcedRemovals(BTreeMap<NodeId, ForcedRemoval>);

impl ForcedRemovals {
    /// Take `request` as number `number`.
    ///
    /// # Errors
    /// Why not.
    pub(super) fn propose(
        &mut self,
        number: u64,
        request: &ForcedRequest,
        drains: bool,
    ) -> Result<(), String> {
        let node = request.node;
        if !drains {
            return Err(format!("node {} does not drain", node.0));
        }
        if request.shards.is_empty() {
            return Err(format!(
                "no shard can be helped by forcing out node {}",
                node.0
            ));
        }
        if request.proposer.trim().is_empty() || request.reason.trim().is_empty() {
            return Err("it needs an admin's name and a reason".to_owned());
        }
        if let Some(there) = self.0.get(&node).filter(|r| r.holds_at(request.at_ms)) {
            return Err(format!(
                "request {} for this node is not over",
                there.number
            ));
        }
        let made = ForcedRemoval {
            number,
            request: request.clone(),
            approved: None,
        };
        self.0.insert(node, made);
        Ok(())
    }

    /// Take the answer of `admin` to request `number`.
    ///
    /// # Errors
    /// Why not.
    pub(super) fn answer(
        &mut self,
        number: u64,
        admin: &str,
        approve: bool,
        at_ms: u64,
    ) -> Result<(), String> {
        let found = self.0.values_mut().find(|r| r.number == number);
        let Some(request) = found.filter(|r| r.holds_at(at_ms)) else {
            return Err("there is no such request, or it is over".to_owned());
        };
        if !approve {
            // Anybody may say no, also who proposed it, and also after a yes.
            let node = request.request.node;
            self.0.remove(&node);
            return Ok(());
        }
        if admin.trim().is_empty() || same_person(admin, &request.request.proposer) {
            return Err("another admin than the one who proposed it has to approve".to_owned());
        }
        if let Some(before) = &request.approved {
            return Err(format!("{} has approved it already", before.admin));
        }
        request.approved = Some(Approved {
            admin: admin.to_owned(),
            at_ms,
        });
        Ok(())
    }

    /// `node` does not drain any more, or has gone.
    pub(super) fn end(&mut self, node: NodeId) {
        self.0.remove(&node);
    }

    /// All of them, also those whose time is over.
    pub fn all(&self) -> impl Iterator<Item = &ForcedRemoval> {
        self.0.values()
    }

    /// The one with this number.
    #[cfg(test)]
    pub fn numbered(&self, number: u64) -> Option<&ForcedRemoval> {
        self.all().find(|r| r.number == number)
    }
}

/// Names of people are compared without case, and any space is as good as another: `CN=Ada` who approves what
/// `CN=ada` proposed is most likely one person with two certificates.
fn same_person(a: &str, b: &str) -> bool {
    let plain = |name: &str| {
        let name = name.trim();
        let name = name.strip_prefix("CN=").unwrap_or(name);
        let words: Vec<_> = name.split_whitespace().collect();
        words.join(" ").to_lowercase()
    };
    plain(a) == plain(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEAD: NodeId = NodeId(3);

    fn asked(by: &str, at_ms: u64) -> ForcedRequest {
        let shown = Shown {
            unsure: BTreeSet::from([2]),
            silent: BTreeSet::new(),
        };
        ForcedRequest {
            node: DEAD,
            reason: "its board is burnt".into(),
            proposer: by.into(),
            at_ms,
            shards: BTreeMap::from([(Uuid::from_u128(1), shown)]),
            beyond_help: BTreeSet::new(),
        }
    }

    /// R3-13: two admins, and the same one twice is not two.
    #[test]
    fn a_forced_removal_takes_two_admins() {
        let mut all = ForcedRemovals::default();
        all.propose(7, &asked("CN=ada l", 1_000), true).unwrap();
        for same in ["CN=ada  l", "CN=Ada L", "CN= ada l ", ""] {
            assert!(all.answer(7, same, true, 2_000).is_err(), "{same:?}");
            assert_eq!(all.numbered(7).unwrap().approved, None);
        }
        assert!(all.answer(8, "CN=bob", true, 2_000).is_err(), "no such one");
        all.answer(7, "CN=bob", true, 2_000).unwrap();
        let approved = all.numbered(7).unwrap().approved.clone().unwrap();
        assert_eq!((approved.admin.as_str(), approved.at_ms), ("CN=bob", 2_000));
        // A third one cannot make it last longer.
        assert!(all.answer(7, "CN=cleo", true, 9_000).is_err());
        assert_eq!(
            all.numbered(7).unwrap().approved.as_ref().unwrap().at_ms,
            2_000
        );
        // Whoever proposed it can take it back.
        all.answer(7, "CN=ada", false, 3_000).unwrap();
        assert_eq!(all.numbered(7), None);
    }

    /// R3-13: an hour to answer, and an hour from the answer.
    #[test]
    fn a_forced_removal_is_over_after_an_hour() {
        let mut all = ForcedRemovals::default();
        all.propose(7, &asked("CN=ada", 1_000), true).unwrap();
        assert!(all.numbered(7).unwrap().holds_at(1_000 + HOLDS_MS - 1));
        assert!(!all.numbered(7).unwrap().holds_at(1_000 + HOLDS_MS));
        assert!(all.answer(7, "CN=bob", true, 1_000 + HOLDS_MS).is_err());
        // One at a time, until it is over.
        assert!(all.propose(8, &asked("CN=bob", 2_000), true).is_err());
        all.answer(7, "CN=bob", true, 50_000).unwrap();
        assert!(all.numbered(7).unwrap().holds_at(1_000 + HOLDS_MS));
        assert!(!all.numbered(7).unwrap().holds_at(50_000 + HOLDS_MS));
        assert!(all
            .propose(8, &asked("CN=bob", 1_000 + HOLDS_MS), true)
            .is_err());
        all.propose(8, &asked("CN=bob", 50_000 + HOLDS_MS), true)
            .unwrap();
        assert_eq!(all.numbered(7), None);
        assert_eq!(all.numbered(8).unwrap().approved, None, "asked anew");
    }

    /// R3-13: only a node that drains, and only if it helps a shard.
    #[test]
    fn a_forced_removal_is_part_of_a_drain() {
        let mut all = ForcedRemovals::default();
        assert!(all.propose(7, &asked("CN=ada", 1), false).is_err());
        let mut no_shard = asked("CN=ada", 1);
        no_shard.shards.clear();
        no_shard.beyond_help.insert(Uuid::from_u128(1));
        assert!(all.propose(7, &no_shard, true).is_err());
        let no_reason = ForcedRequest {
            reason: " ".into(),
            ..asked("CN=ada", 1)
        };
        assert!(all.propose(7, &no_reason, true).is_err());
        assert!(all.propose(7, &asked(" ", 1), true).is_err());
        assert_eq!(all, ForcedRemovals::default());
        all.propose(7, &asked("CN=ada", 1), true).unwrap();
        all.end(DEAD);
        assert_eq!(all, ForcedRemovals::default());
    }
}
