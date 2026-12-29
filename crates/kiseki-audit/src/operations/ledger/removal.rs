//! When records of operations leave the log (`I-A8`, ADR-009 §3–§5).
//!
//! The group's leader looks what may go and proposes it, with its clock. What a command says is
//! judged again when it is carried out, by what the ledger holds then: a hold that came
//! before it wins, and so does a time that most of the nodes have not reached.

use std::collections::BTreeMap;

use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Ledger, OfNode, OfTenant};
use crate::audit_retention_kernel::{horizon_moves, record_may_leave, retention_has_ended};
use crate::operations::limits::{Limits, OwnLimits, SetLimits, Since};
use crate::operations::places::Listed;
use crate::operations::ship::Stored;

/// `δ_A`: what a node hands over in time is there after that.
pub const WINDOW_MS: u64 = 60_000;
/// So many removals are proposed at a time. If there are as many, there may be more.
pub const REMOVALS: usize = 64;

/// Whose limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitsOf {
    /// All nodes that have none of their own.
    Cluster,
    /// The segments that this node wrote.
    Node(NodeId),
}

/// The records of a tenant at a node that ended before `to_ms` leave the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remove {
    /// Who wrote them.
    pub node: NodeId,
    /// Whose.
    pub tenant: OrgId,
    /// The horizon from then on.
    pub to_ms: u64,
    /// By the clock of the leader.
    pub at_ms: u64,
}

/// What a node has for its records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Room {
    /// Of its disks, in bytes. 0: not known, and then there is no limit by size.
    pub capacity: u64,
    /// So many bytes are on all disks for each 100 of a segment.
    pub stored_percent: u64,
}

impl Room {
    /// So many bytes of segments. `None` if it is not known.
    #[must_use]
    pub fn fits(&self) -> Option<u64> {
        let all = u128::from(self.capacity) * 100;
        let fits = all.checked_div(u128::from(self.stored_percent));
        let fits = fits.filter(|_| self.capacity > 0);
        fits.and_then(|fits| u64::try_from(fits).ok())
    }
}

/// So many bytes of segments a node has room for, if nothing else were there. Less counts only
/// for records that are made after it was told: a node that starts without some of its disks
/// does not lose the records that it had room for. What it says first counts for all: nobody had
/// promised more.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fits(Since);

impl Default for Fits {
    fn default() -> Self {
        // Nobody knows.
        Self(Since::begin(u64::MAX))
    }
}

impl Fits {
    fn set(&mut self, at_ms: u64, room: Room) {
        let Some(fits) = room.fits() else { return };
        if self.known().is_none() {
            self.0 = Since::begin(fits);
        }
        self.0.set(at_ms, fits);
    }

    fn known(&self) -> Option<u64> {
        Some(self.0.now()).filter(|fits| *fits < u64::MAX)
    }
}

/// Who has a hold on a tenant's records. Neither may lift the other's: it may be about them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeldBy {
    /// The tenant's own admin.
    Tenant,
    /// A cluster admin.
    Cluster,
}

/// Since when each of them has one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Holds {
    tenant: Option<u64>,
    cluster: Option<u64>,
}

/// What a hold covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// Since when the tenant's own admin has one.
    pub by_tenant_ms: Option<u64>,
    /// Since when a cluster admin has one.
    pub by_cluster_ms: Option<u64>,
    /// Some node has no records any more of what ended before this. What ended later is there,
    /// or told to be missing.
    pub from_ms: u64,
}

/// The limits of the cluster, and of the nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AllLimits {
    cluster: Limits,
    /// Of nodes that have some of their own.
    nodes: BTreeMap<u64, OwnLimits>,
}

impl AllLimits {
    fn of(&self, node: u64) -> Limits {
        let own = self.nodes.get(&node);
        own.map_or_else(|| self.cluster.clone(), |own| own.or(&self.cluster))
    }
}

impl OfNode {
    /// When it was last away from the group, or it may have been. That it hands over every
    /// few seconds is how the group knows. One that was taken out owes nothing any more.
    fn away_ms(&self, now_ms: u64) -> u64 {
        if self.gone {
            self.complete_to_ms
        } else if self.complete_to_ms.saturating_add(WINDOW_MS) < now_ms {
            now_ms
        } else {
            self.steady_since_ms
        }
    }
}

impl OfTenant {
    /// Where the segments can be parted, the last first: all that begins after such an end is of
    /// a later time than all before it. Two may have records of one millisecond, and one that came late
    /// may lie in the middle of another.
    fn ends(&self) -> impl Iterator<Item = u64> + '_ {
        let mut next = u64::MAX;
        self.segments.iter().rev().filter_map(move |s| {
            let end = s.ended_ms.1 + 1;
            let parts = next >= end;
            next = next.min(s.ended_ms.0);
            parts.then_some(end)
        })
    }

    /// The end of the first segments that all end before `to_ms`.
    fn end_of_those_before(&self, to_ms: u64) -> Option<u64> {
        self.ends().find(|end| *end <= to_ms)
    }

    /// The end of the first segment, and of those that cannot be told from it by their time.
    fn end_of_the_first(&self) -> Option<u64> {
        self.ends().last()
    }

    fn size(&self) -> u64 {
        self.size_from(0)
    }

    /// Of those that end at `from_ms` or later.
    fn size_from(&self, from_ms: u64) -> u64 {
        let there = self.segments.iter().filter(|s| s.ended_ms.1 >= from_ms);
        there.map(|s| s.bytes).fold(0, u64::saturating_add)
    }

    /// What ended before this may leave as far as the receiver is concerned.
    fn fetched_to(&self, has_receiver: bool) -> u64 {
        let all = u64::MAX;
        let fetched = || self.end_of_those_before(self.confirmed_ms).unwrap_or(0);
        if has_receiver {
            fetched()
        } else {
            all
        }
    }
}

impl Ledger {
    /// What more than half of the nodes have reached by their own clocks, and have handed over.
    /// Whatever the clock of one node says, the leader's too, this is not later than now. `None` as long
    /// as there are not two: nobody can tell then whether the one is right.
    pub(crate) fn reached_ms(&self) -> Option<u64> {
        let there = self.nodes.values();
        let there = there.filter(|node| !node.gone && node.last.is_some());
        let mut reached: Vec<_> = there.map(|node| node.complete_to_ms).collect();
        reached.sort_unstable_by(|a, b| b.cmp(a));
        let most = reached.get(reached.len() / 2).copied();
        most.filter(|_| reached.len() > 1)
    }

    /// Whether nothing leaves any more, because half of the nodes or more have handed over
    /// nothing for `for_ms`. It is so until they are back, or were taken out of the cluster.
    #[must_use]
    pub fn stands_still(&self, for_ms: u64, now_ms: u64) -> bool {
        let reached = self.reached_ms();
        reached.is_some_and(|reached| reached.saturating_add(for_ms) < now_ms)
    }

    /// `node` handed over what is complete to `complete_to_ms`, and that was `at_ms` by the
    /// leader's clock. One that was longer than a window without the group was away until then, also if it
    /// comes up with it in small steps.
    pub(super) fn heard(&mut self, node: NodeId, complete_to_ms: u64, at_ms: u64) {
        if complete_to_ms.saturating_add(WINDOW_MS) >= at_ms {
            return;
        }
        // Not until a time that is to come.
        let reached = self.reached_ms().unwrap_or(0).saturating_add(WINDOW_MS);
        if let Some(node) = self.nodes.get_mut(&node.0) {
            node.steady_since_ms = node.steady_since_ms.max(at_ms.min(reached));
        }
    }

    /// What `node` has for its records, from `at_ms` on.
    pub(super) fn set_room(&mut self, node: NodeId, at_ms: u64, room: Room) {
        let at_ms = at_ms.max(self.reached_ms().unwrap_or(0));
        let node = self.nodes.entry(node.0).or_default();
        node.fits.set(at_ms, room);
    }

    /// What the tenants have at `node` that nothing keeps, which is what counts for the limit.
    fn counted(&self, node: &OfNode) -> BTreeMap<Uuid, u64> {
        let free = node.tenants.iter().filter(|(id, _)| !self.is_held(**id));
        let sizes = free.map(|(id, tenant)| {
            let fetched = tenant.fetched_to(self.has_receiver(*id));
            let waits = tenant.size_from(fetched);
            (*id, tenant.size() - waits)
        });
        sizes.filter(|(_, size)| *size > 0).collect()
    }

    /// For [`crate::operations::places`].
    #[must_use]
    pub fn listed(&self) -> Listed {
        let there = self.nodes.iter().filter(|(_, node)| !node.gone);
        let own = |tenant: &Uuid| {
            let held = self.is_held(*tenant);
            let of = self.nodes.values().filter_map(|n| n.tenants.get(tenant));
            let kept = of.map(|t| {
                let from = if held { 0 } else { t.fetched_to(true) };
                t.size_from(from)
            });
            kept.fold(0, u64::saturating_add)
        };
        let with_receiver = self.pipelines.iter().filter(|(_, p)| p.is_on());
        let kept = self.holds.keys().chain(with_receiver.map(|(t, _)| t));
        Listed {
            nodes: there.map(|(id, node)| (*id, node.fits.known())).collect(),
            kept: kept.map(|t| (*t, own(t))).collect(),
        }
    }

    pub(crate) fn is_held(&self, tenant: Uuid) -> bool {
        self.holds.contains_key(&tenant)
    }

    /// One of those with a hold.
    pub(crate) fn any_held(&self) -> Option<Uuid> {
        self.holds.keys().next().copied()
    }

    /// Those whose time counts.
    pub(crate) fn there(&self) -> Vec<NodeId> {
        let there = self.nodes.iter();
        let there = there.filter(|(_, node)| !node.gone && node.last.is_some());
        there.map(|(id, _)| NodeId(*id)).collect()
    }

    /// Whether `tenant` has the most of what is there, and all together more than there may be
    /// for one that was made at `made_ms` to stay.
    fn is_over(
        &self,
        node: (NodeId, &OfNode),
        counted: &BTreeMap<Uuid, u64>,
        tenant: Uuid,
        made_ms: u64,
    ) -> bool {
        let (id, node) = node;
        let all = counted.values().copied().fold(0, u64::saturating_add);
        let most = counted.values().max();
        let share = self.limits.of(id.0).share(made_ms, node.fits.0.of(made_ms));
        all > share && counted.get(&tenant) == most
    }

    /// Whether the horizon may be at `to_ms` at `at_ms`, by what is there now.
    fn may_remove(&self, remove: &Remove) -> bool {
        let Some(reached) = self.reached_ms() else {
            return false;
        };
        let Some(node) = self.nodes.get(&remove.node.0) else {
            return false;
        };
        let Some(tenant) = node.tenants.get(&remove.tenant.0) else {
            return false;
        };
        let (to, now) = (remove.to_ms, remove.at_ms.min(reached));
        // Nothing before the horizon stays, and nothing after it goes.
        let is_between = tenant.end_of_those_before(to) == Some(to);
        let limits = self.limits.of(remove.node.0);
        let mut goes = tenant.segments.iter().filter(|s| s.ended_ms.1 < to);
        // The first record of a segment has the highest limit.
        let ended = |s: &Stored| retention_has_ended(to, now, limits.kept_ms(s.ended_ms.0));
        let counted = self.counted(node);
        let over = |s: &Stored| {
            let made_ms = s.ended_ms.0;
            self.is_over((remove.node, node), &counted, remove.tenant.0, made_ms)
        };
        let held = self.is_held(remove.tenant.0);
        // Only the first go because there are too many: the next command counts again.
        let first = tenant.end_of_the_first() == Some(to);
        let has_receiver = self.has_receiver(remove.tenant.0);
        let confirmed = |s: &Stored| s.ended_ms.1 < tenant.confirmed_ms;
        is_between
            && horizon_moves(
                tenant.horizon_ms,
                to,
                node.complete_to_ms,
                node.away_ms(now),
                now,
                WINDOW_MS,
            )
            && goes.all(|s| {
                record_may_leave(
                    held,
                    has_receiver,
                    confirmed(s),
                    ended(s),
                    true,
                    first && over(s),
                )
            })
    }

    /// The records leave, the horizon moves, and the ledger says where it is: one step. Gives
    /// the segments that nobody owes any more. `None`, and nothing is changed, if they may not go.
    pub fn remove(&mut self, remove: &Remove) -> Option<Vec<CompositionId>> {
        if !self.may_remove(remove) {
            return None;
        }
        let node = self.nodes.get_mut(&remove.node.0)?;
        let tenant = node.tenants.get_mut(&remove.tenant.0)?;
        tenant.horizon_ms = remove.to_ms;
        tenant.lost.retain(|lost| lost.to_ms > remove.to_ms);
        let mut gone = Vec::new();
        tenant.segments.retain(|s| {
            let stays = s.ended_ms.1 >= remove.to_ms;
            if !stays {
                gone.push(s.object);
                tenant.given_up.remove(&s.object.0);
            }
            stays
        });
        Some(gone)
    }

    /// What may go at `now_ms`, each after those before it, and [`REMOVALS`] at most. The
    /// nodes take turns: one of which much goes does not keep the others back.
    #[must_use]
    pub fn removable(&self, now_ms: u64) -> Vec<Remove> {
        let mut then = self.clone();
        let mut all = Vec::new();
        let mut nodes: Vec<u64> = self.nodes.keys().copied().collect();
        while !nodes.is_empty() {
            nodes.retain(|id| {
                let next = then.next_removal(NodeId(*id), now_ms);
                let next =
                    next.filter(|remove| all.len() < REMOVALS && then.remove(remove).is_some());
                all.extend(next);
                next.is_some()
            });
        }
        all
    }

    fn next_removal(&self, id: NodeId, at_ms: u64) -> Option<Remove> {
        let now_ms = at_ms.min(self.reached_ms()?);
        let node = self.nodes.get(&id.0)?;
        let limits = self.limits.of(id.0);
        let remove = |tenant: Uuid, to_ms| Remove {
            node: id,
            tenant: OrgId(tenant),
            to_ms,
            at_ms,
        };
        let by_time = node.tenants.iter().filter_map(|(tenant, of)| {
            let is_over = |s: &&Stored| {
                retention_has_ended(s.ended_ms.1 + 1, now_ms, limits.kept_ms(s.ended_ms.0))
            };
            let last = of.segments.iter().take_while(is_over).last()?;
            let fetched = of.fetched_to(self.has_receiver(*tenant));
            let to = of.end_of_those_before(fetched.min(last.ended_ms.1 + 1))?;
            Some(remove(*tenant, to))
        });
        let counted = self.counted(node);
        let most = counted.iter().max_by_key(|(_, size)| **size);
        let by_size = most.and_then(|(tenant, _)| {
            let to = node.tenants[tenant].end_of_the_first()?;
            Some(remove(*tenant, to))
        });
        let mut may = by_time.chain(by_size);
        may.find(|r| self.may_remove(r))
    }

    /// From `at_ms` on, or from when most nodes have reached, if the leader's clock is behind.
    /// `false`, and nothing is changed, if it is not admitted or nobody has heard of the node.
    pub(super) fn set_limits(&mut self, of: LimitsOf, at_ms: u64, to: SetLimits) -> bool {
        if !to.are_admitted() {
            return false;
        }
        let at_ms = at_ms.max(self.reached_ms().unwrap_or(0));
        match of {
            LimitsOf::Cluster => self.limits.cluster.set(at_ms, to),
            LimitsOf::Node(node) if self.nodes.contains_key(&node.0) => {
                let own = self.limits.nodes.entry(node.0).or_default();
                own.set(&self.limits.cluster, at_ms, to);
            }
            LimitsOf::Node(_) => return false,
        }
        true
    }

    /// So long is a record of `node` kept that was made at `made_ms`.
    #[cfg(test)]
    pub(crate) fn kept_ms(&self, node: NodeId, made_ms: u64) -> u64 {
        self.limits.of(node.0).kept_ms(made_ms)
    }

    /// The limits for records that are made now: the cluster's, and then what counts for the nodes
    /// that have one of their own.
    #[must_use]
    pub fn limits(&self) -> Vec<(LimitsOf, SetLimits)> {
        let nodes = self.limits.nodes.iter();
        let nodes = nodes.map(|(id, _)| (LimitsOf::Node(NodeId(*id)), self.limits.of(*id).now()));
        std::iter::once((LimitsOf::Cluster, self.limits.cluster.now()))
            .chain(nodes)
            .collect()
    }

    /// Nothing of `tenant` leaves any more, or it may again. It covers what is at or after the
    /// horizons that [`Self::of`] tells of.
    pub(super) fn hold(&mut self, tenant: OrgId, by: HeldBy, since_ms: Option<u64>) {
        let holds = self.holds.entry(tenant.0).or_default();
        let one = match by {
            HeldBy::Tenant => &mut holds.tenant,
            HeldBy::Cluster => &mut holds.cluster,
        };
        // The first counts: it has held since then.
        *one = since_ms.map(|ms| one.unwrap_or(ms));
        if *holds == Holds::default() {
            self.holds.remove(&tenant.0);
        }
    }

    /// Who has a hold on the records of `tenant`, and from when on they are there.
    #[must_use]
    pub fn held(&self, tenant: OrgId) -> Held {
        let holds = self.holds.get(&tenant.0).copied().unwrap_or_default();
        let tenants = self.nodes.values().filter_map(|n| n.tenants.get(&tenant.0));
        Held {
            by_tenant_ms: holds.tenant,
            by_cluster_ms: holds.cluster,
            from_ms: tenants.map(|t| t.horizon_ms).max().unwrap_or(0),
        }
    }
}

#[cfg(test)]
#[path = "removal_tests.rs"]
pub(crate) mod tests;
