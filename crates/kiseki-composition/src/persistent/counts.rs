//! What the objects of a namespace add up to (`I-T2`; ADR-025, amendment of 2026-12-30, Q3), and
//! how much its shards have (`I-L6`; ADR-033 §3b).
//! The numbers change in the batch that changes the rows, so a crash cannot part them.

use std::collections::HashMap;

use kiseki_common::ids::{CompositionId, NamespaceId};
use serde::{Deserialize, Serialize};

use super::error::PersistentStoreError;
use super::storage::CompositionStorage;
use crate::composition::Composition;

/// `I-SF1`: no larger object is kept in a shard's log. One that is not larger can be, or be a chunk.
const SMALL: u64 = 64 * 1024;

/// Bytes, as clients see them: before they are compressed, shared or cut into fragments.
///
/// New fields go to the end: an older version reads what is before them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    /// Of what is there.
    there: i128,
    /// Of what was replaced and has a row still.
    replaced: i128,
    /// How many rows there are, whatever they are of.
    rows: i128,
    /// The bytes of small objects, there or replaced.
    small: i128,
}

impl Counts {
    /// What `row` adds.
    #[must_use]
    pub fn of(row: &Composition) -> Self {
        let mut counts = Self {
            rows: 1,
            ..Self::default()
        };
        if !row.node.is_file() {
            return counts;
        }
        if row.size <= SMALL {
            counts.small = row.size.into();
        }
        if row.node.replaced_by.is_some() {
            counts.replaced = row.size.into();
        } else {
            counts.there = row.size.into();
        }
        counts
    }

    /// The bytes of what is there.
    #[must_use]
    pub fn there(self) -> u64 {
        whole(self.there)
    }

    /// The bytes of what was replaced and has a row still.
    #[must_use]
    pub fn replaced(self) -> u64 {
        whole(self.replaced)
    }

    /// How many rows there are.
    #[must_use]
    pub fn rows(self) -> u64 {
        whole(self.rows)
    }

    /// The bytes of the objects that are small enough for a shard's log.
    #[must_use]
    pub fn small(self) -> u64 {
        whole(self.small)
    }

    #[must_use]
    pub(crate) fn and(self, more: Self) -> Self {
        Self {
            there: self.there + more.there,
            replaced: self.replaced + more.replaced,
            rows: self.rows + more.rows,
            small: self.small + more.small,
        }
    }

    #[must_use]
    pub(crate) fn less(self, other: Self) -> Self {
        self.and(Self {
            there: -other.there,
            replaced: -other.replaced,
            rows: -other.rows,
            small: -other.small,
        })
    }

    pub(super) fn is_nothing(self) -> bool {
        self == Self::default()
    }
}

fn whole(sum: i128) -> u64 {
    // A sum below nothing is wrong, and is corrected by the next count.
    u64::try_from(sum.max(0)).unwrap_or(u64::MAX)
}

/// The rows that one batch changes. One can be changed twice in it.
#[derive(Default)]
pub(super) struct Tally {
    rows: HashMap<CompositionId, [Option<(NamespaceId, Counts)>; 2]>,
}

impl Tally {
    /// The batch leaves the row of `id` as `after`.
    pub(super) fn change(
        &mut self,
        store: &impl CompositionStorage,
        id: CompositionId,
        after: Option<&Composition>,
    ) -> Result<(), PersistentStoreError> {
        let share = |row: &Composition| (row.namespace_id, Counts::of(row));
        let after = after.map(share);
        match self.rows.entry(id) {
            std::collections::hash_map::Entry::Occupied(mut row) => row.get_mut()[1] = after,
            std::collections::hash_map::Entry::Vacant(row) => {
                row.insert([store.get(id)?.as_ref().map(share), after]);
            }
        }
        Ok(())
    }

    /// What the batch adds to each namespace.
    pub(super) fn adds(self) -> HashMap<NamespaceId, Counts> {
        let mut adds: HashMap<NamespaceId, Counts> = HashMap::new();
        for [before, after] in self.rows.into_values() {
            if let Some((ns, counts)) = before {
                let sum = adds.entry(ns).or_default();
                *sum = sum.less(counts);
            }
            if let Some((ns, counts)) = after {
                let sum = adds.entry(ns).or_default();
                *sum = sum.and(counts);
            }
        }
        adds.retain(|_, sum| !sum.is_nothing());
        adds
    }
}
