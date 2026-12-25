//! What of a shard's intents is in its log: exactly (ADR-047 Rev-3, `I-L16`).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::intent::PerspectiveSeq;

/// Sequences above the floor at which nothing new is taken any more: the floor
/// does not move, and every node holds them in memory.
pub(crate) const ABOVE_MAX: usize = 2_000_000;

/// The replicated answer to "is this intent in the log already?".
///
/// At or below the floor every sequence is in the log, or was never
/// acknowledged and never will be. Above it the set says which are in the log.
/// Only [`Self::settle`] forgets a sequence, and only one the floor has passed.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Settled {
    floor: Option<PerspectiveSeq>,
    above: BTreeSet<PerspectiveSeq>,
}

impl Settled {
    /// Whether incorporating `seq` must do nothing: it is in the log, or the
    /// floor has ruled it out.
    #[must_use]
    pub fn covers(&self, seq: PerspectiveSeq) -> bool {
        self.is_below(seq) || self.above.contains(&seq)
    }

    /// Whether `seq` is at or below the floor.
    #[must_use]
    pub fn is_below(&self, seq: PerspectiveSeq) -> bool {
        self.floor.is_some_and(|floor| seq <= floor)
    }

    /// `seq` enters the log. Returns `false`, and changes nothing, when
    /// [`Self::covers`] it: the caller must not append it then.
    #[must_use]
    pub fn enter(&mut self, seq: PerspectiveSeq) -> bool {
        let in_log = self.above.contains(&seq);
        let enters = crate::shard_kernel::intent_enters(self.is_below(seq), in_log);
        if enters {
            self.above.insert(seq);
        }
        enters
    }

    /// Raise the floor to `floor`; it never goes down. Returns the sequences
    /// it passed that are in the log.
    pub fn settle(&mut self, floor: PerspectiveSeq) -> BTreeSet<PerspectiveSeq> {
        if self.is_below(floor) {
            return BTreeSet::new();
        }
        let mut above = self.above.split_off(&floor);
        let at = above.take(&floor);
        let mut passed = std::mem::replace(&mut self.above, above);
        passed.extend(at);
        self.floor = Some(floor);
        passed
    }

    /// Take over what another shard's log has, with the part of the keys that
    /// it gives away (ADR-034 §2a). `false`, and no change, if its floor is
    /// higher: what it has below that is known nowhere else.
    #[must_use]
    pub(crate) fn join(&mut self, other: &Self) -> bool {
        if other.floor > self.floor {
            return false;
        }
        let above = other.above.iter().filter(|s| Some(**s) > self.floor);
        self.above.extend(above);
        true
    }

    /// The floor, once there is one.
    #[must_use]
    pub fn floor(&self) -> Option<PerspectiveSeq> {
        self.floor
    }

    /// How many sequences above the floor are in the log.
    #[must_use]
    pub fn len_above(&self) -> usize {
        self.above.len()
    }
}
