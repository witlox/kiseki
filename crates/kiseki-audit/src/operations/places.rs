//! Who gets no place for its records, because the disks have as much of them as they may
//! (ADR-009 §4, "How the ceiling is kept").
//!
//! Every node says how full its fullest device is of segments, as it measured it. The group's
//! leader keeps the last word of each in memory, and answers from that. Nothing of it is in the
//! group's log, so voters of two versions cannot come apart over it.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use kiseki_common::ids::{NodeId, OrgId};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

use super::ledger::Room;

/// From here on nobody gets a place, in thousandths of a device ...
const STOP: u64 = 90;
/// ... until it is below this.
const GO_ON: u64 = 85;
/// Records that something keeps may take so much of all devices together.
const KEPT: u64 = 80;
/// A word counts for as long, and so does an answer.
pub const LASTS: Duration = Duration::from_secs(60);

/// What a node measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filled {
    /// The device of which segments take the largest part.
    pub device: [u8; 16],
    /// So many bytes of it, in the list or not.
    pub taken: u64,
    /// Its size.
    pub total: u64,
    /// What the node has for segments.
    pub room: Room,
}

impl Filled {
    /// In thousandths.
    #[must_use]
    pub fn part(&self) -> u64 {
        let part = u128::from(self.taken) * 1000;
        let part = part.checked_div(u128::from(self.total)).unwrap_or(0);
        u64::try_from(part).unwrap_or(u64::MAX)
    }
}

/// Who gets no place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Full {
    /// Nobody gets one.
    All,
    /// These do not.
    These(HashSet<OrgId>),
}

impl Default for Full {
    fn default() -> Self {
        Self::These(HashSet::new())
    }
}

impl Full {
    /// Whether `tenant` gets none.
    #[must_use]
    pub fn is_for(&self, tenant: &OrgId) -> bool {
        match self {
            Self::All => true,
            Self::These(tenants) => tenants.contains(tenant),
        }
    }
}

/// The leader's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Places {
    /// `None`: it leads only since a moment ago, and has not heard from every node.
    pub full: Option<Full>,
    /// What the smallest node has for segments: each writes to the disks of all, so none may
    /// count on more. `None` if some node has not said what it has.
    pub smallest: Option<Room>,
    /// What the group goes by for the node that asked. `None` if it was not told yet.
    pub known: Option<u64>,
}

/// What the ledger says of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listed {
    /// The nodes that were not taken out, and how much the group believes that each has room
    /// for.
    pub nodes: BTreeMap<u64, Option<u64>>,
    /// The tenants whose records something keeps, and how much they have.
    pub kept: BTreeMap<Uuid, u64>,
}

/// The last word of each node.
#[derive(Debug, Default)]
pub struct Fills {
    words: BTreeMap<u64, (Instant, Filled)>,
    /// Since when there is always one that counts.
    since: Option<Instant>,
    stopped: bool,
}

impl Fills {
    /// `node` says this at `now`.
    pub fn hear(&mut self, now: Instant, node: NodeId, filled: Filled) {
        if !self.words.values().any(|word| counts(word, now)) {
            (self.since, self.stopped) = (Some(now), false);
        }
        self.words.insert(node.0, (now, filled));
    }

    /// What `node` is told at `now`.
    pub fn places(&mut self, now: Instant, node: NodeId, listed: &Listed) -> Places {
        let is_there = |id: &u64| listed.nodes.contains_key(id);
        self.words
            .retain(|id, word| is_there(id) || counts(word, now));
        let fresh = self.words.iter().filter(|(_, word)| counts(word, now));
        let fullest = fresh.max_by_key(|(_, (_, filled))| filled.part());
        let part = fullest.map_or(0, |(_, (_, filled))| filled.part());
        let stopped = part >= if self.stopped { GO_ON } else { STOP };
        if let Some((node, (_, filled))) = fullest.filter(|_| stopped && !self.stopped) {
            tracing::error!(
                node,
                device = %Uuid::from_bytes(filled.device),
                taken = filled.taken,
                total = filled.total,
                "no operation of any tenant leaves an audit record: this device has as much \
                 of them as it may. A larger one helps at once, a lower limit only later"
            );
        } else if self.stopped && !stopped {
            tracing::warn!("operations leave audit records again");
        }
        self.stopped = stopped;

        let has_said = |id: &u64| self.words.get(id);
        let all_said = listed.nodes.keys().all(|id| has_said(id).is_some());
        let rooms = self.words.values().map(|(_, filled)| filled.room);
        let smallest = rooms.filter_map(|room| Some((room.fits()?, room)));
        let smallest = smallest.min_by_key(|(fits, _)| *fits);
        let new = self.since.is_none_or(|since| now - since < LASTS);
        let heard = |id: &u64| has_said(id).is_some_and(|word| counts(word, now));
        let full = if stopped {
            Some(Full::All)
        } else if new && !listed.nodes.keys().all(heard) {
            None
        } else {
            let fits = smallest.map(|(fits, _)| fits);
            Some(Full::These(kept_without(
                &listed.kept,
                fits,
                listed.nodes.len(),
            )))
        };
        Places {
            full,
            smallest: smallest.filter(|_| all_said).map(|(_, room)| room),
            known: listed.nodes.get(&node.0).copied().flatten(),
        }
    }
}

fn counts((said, _): &(Instant, Filled), now: Instant) -> bool {
    now.saturating_duration_since(*said) < LASTS
}

/// Those that have as much as is free of what the kept may take together. So one alone gets
/// half of it, two get a third each, and there is always some for the next.
fn kept_without(kept: &BTreeMap<Uuid, u64>, fits: Option<u64>, nodes: usize) -> HashSet<OrgId> {
    let Some(fits) = fits else {
        return HashSet::new();
    };
    let may = u128::from(fits) * nodes as u128 * u128::from(KEPT) / 1000;
    let take: u128 = kept.values().map(|bytes| u128::from(*bytes)).sum();
    let free = may.saturating_sub(take);
    let without = kept.iter().filter(|(_, own)| u128::from(**own) >= free);
    without.map(|(tenant, _)| OrgId(*tenant)).collect()
}

/// What the spool may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpoolRoom {
    /// By the rules.
    pub may_take: u64,
    /// What the file system really has left.
    pub disk_free: u64,
}

/// What is in the spool, and whose.
#[derive(Debug, Default)]
pub struct InSpool {
    /// Of files that this start of the node wrote. Others are nobody's.
    own: BTreeMap<Uuid, u64>,
    files: BTreeMap<(u64, u64), Vec<(Uuid, u64)>>,
}

impl InSpool {
    /// A file was closed that has `bytes` of records, and so many of each tenant.
    pub fn add(&mut self, file: (u64, u64), bytes: u64, records: &BTreeMap<Uuid, u64>) {
        let all: u64 = records.values().sum();
        let share = |count: u64| {
            let share = u128::from(bytes) * u128::from(count) / u128::from(all.max(1));
            u64::try_from(share).unwrap_or(u64::MAX)
        };
        let shares: Vec<_> = records.iter().map(|(t, n)| (*t, share(*n))).collect();
        for (tenant, bytes) in &shares {
            *self.own.entry(*tenant).or_default() += bytes;
        }
        self.files.insert(file, shares);
    }

    /// Only these files are still there.
    pub fn keep(&mut self, there: &HashSet<(u64, u64)>) {
        let own = &mut self.own;
        self.files.retain(|file, shares| {
            let stays = there.contains(file);
            for (tenant, bytes) in shares.iter().filter(|_| !stays) {
                if let Some(all) = own.get_mut(tenant) {
                    *all = all.saturating_sub(*bytes);
                }
            }
            stays
        });
        own.retain(|_, bytes| *bytes > 0);
    }

    /// Who gets no place, if the files take `all` bytes.
    #[must_use]
    pub fn full(&self, all: u64, room: SpoolRoom) -> Full {
        let may = room.may_take / 10 * 9;
        let free = may.saturating_sub(all).min(room.disk_free);
        if free == 0 {
            return Full::All;
        }
        let without = self.own.iter().filter(|(_, own)| **own >= free);
        Full::These(without.map(|(tenant, _)| OrgId(*tenant)).collect())
    }
}

#[cfg(test)]
mod tests;
