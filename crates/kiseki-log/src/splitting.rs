//! What a shard's log knows of its splits (ADR-033 §3a).
//!
//! The log of the shard S that is split decides the split. A *begin* names it,
//! a *cut* gives the upper half away at one sequence of S's log, and an *end*
//! closes it. Before the cut an *abort* takes it back. The log of the new
//! shard N opens with the *birth*, which continues S's sequences.
//!
//! A merge (ADR-034 §2a) is a split that gives the whole range away, to the
//! shard above, which takes it with a *join*.

use kiseki_common::ids::{SequenceNumber, ShardId};
use kiseki_common::shard_range::key_in_shard_range_bytes32;
use serde::{Deserialize, Serialize};

use crate::delta::Delta;
use crate::settled::Settled;

/// A split that has begun and not ended.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Begun {
    /// The split's number: a later split of the shard has a higher one.
    pub number: u64,
    /// The new shard.
    pub child: ShardId,
    /// The first key that goes to it.
    pub midpoint: [u8; 32],
    /// Index of the begin in the shard's Raft log.
    pub index: u64,
    /// The whole range goes: the shard is merged into `child`.
    pub whole: bool,
}

/// The part of the shard that a cut gave to another shard.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Child {
    /// The split's number.
    pub number: u64,
    /// Index of the split's begin in the shard's Raft log.
    pub index: u64,
    /// The splits that the new shard comes from, this one last.
    pub born: Vec<Born>,
    /// The new shard.
    pub shard: ShardId,
    /// The first key of the part.
    pub start: [u8; 32],
    /// The first key behind it.
    pub end: [u8; 32],
    /// The cut's sequence in the shard's log.
    pub cut: SequenceNumber,
    /// Which intents the shard's log had at the cut. Empty once the split has
    /// ended: the new shard's log has it then.
    pub settled: Settled,
    /// The copies an acknowledged intent had at the cut.
    pub min_acks: Option<u32>,
}

/// A split that a shard comes from, or one that gave it more by a join.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Born {
    /// The shard that was split.
    pub of: ShardId,
    /// The cut's sequence in that shard's log.
    pub cut: SequenceNumber,
    /// The sequence in this shard's log at which it took the part over: the
    /// cut's for a birth, that of the join for a join.
    pub at: SequenceNumber,
    /// That shard gave all it had: it was merged into another one.
    pub whole: bool,
}

/// The replicated record of a shard's splits.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Splits {
    /// The highest number seen in a begin or an abort.
    highest: u64,
    begun: Option<Begun>,
    children: Vec<Child>,
}

impl Splits {
    /// The split in progress.
    #[must_use]
    pub fn begun(&self) -> Option<&Begun> {
        self.begun.as_ref()
    }

    /// What the shard has given away, oldest first.
    #[must_use]
    pub fn children(&self) -> &[Child] {
        &self.children
    }

    /// The number of the last split that was cut.
    #[must_use]
    pub fn last_cut(&self) -> Option<u64> {
        self.children.last().map(|part| part.number)
    }

    /// The part that split `number` gave away, once it is cut.
    #[must_use]
    pub fn child(&self, number: u64) -> Option<&Child> {
        self.children.iter().find(|c| c.number == number)
    }

    /// The part that is to be the new shard `shard`, or to join it, while the
    /// split is not over. Afterwards it lacks what a birth has to know.
    pub(crate) fn to_be_born(&self, shard: ShardId) -> Option<&Child> {
        let part = self.child(self.begun()?.number)?;
        (part.shard == shard).then_some(part)
    }

    /// Whether the shard has given `key` away.
    #[must_use]
    pub fn gave_away(&self, key: &[u8; 32]) -> bool {
        let has = |c: &Child| key_in_shard_range_bytes32(key, &c.start, &c.end);
        self.children.iter().any(has)
    }

    /// Whether `number` may still begin: neither it nor a later split has
    /// begun or was aborted.
    pub(crate) fn may_begin(&self, number: u64) -> bool {
        self.begun.is_none() && number > self.highest
    }

    /// Whether split `number` can no longer happen: it was aborted, or a later
    /// one came first.
    #[must_use]
    pub fn ruled_out(&self, number: u64) -> bool {
        let begun = self.begun().is_some_and(|b| b.number == number);
        number <= self.highest && !begun && self.child(number).is_none()
    }

    /// The record of split `number`: in progress or not, cut or not.
    #[doc(hidden)]
    #[must_use]
    pub fn for_tests(number: u64, begun: bool, cut: bool) -> Self {
        let shard = ShardId(uuid::Uuid::from_u128(11));
        let mut splits = Self::default();
        splits.begin(Begun {
            number,
            child: shard,
            midpoint: [0x80; 32],
            index: 1,
            whole: false,
        });
        if cut {
            splits.cut(Child {
                number,
                index: 1,
                born: Vec::new(),
                shard,
                start: [0x80; 32],
                end: [0xff; 32],
                cut: SequenceNumber(9),
                settled: Settled::default(),
                min_acks: None,
            });
        }
        splits.begun.take_if(|_| !begun);
        splits
    }

    /// The same, begun for the whole range.
    #[doc(hidden)]
    #[must_use]
    pub fn whole_for_tests(mut self) -> Self {
        if let Some(begun) = &mut self.begun {
            begun.whole = true;
        }
        self
    }

    /// Whether the shard's members have to stay as they are: up to a cut,
    /// which else would not be taken, and in a merge until the other shard has
    /// everything.
    pub(crate) fn holds_members(&self) -> bool {
        self.begun()
            .is_some_and(|b| b.whole || self.child(b.number).is_none())
    }

    pub(crate) fn begin(&mut self, begun: Begun) {
        self.highest = begun.number;
        self.begun = Some(begun);
    }

    /// Rule out split `number`, begun or not. `None`, and no change, if it is
    /// cut already. Else whether it was in progress.
    pub(crate) fn abort(&mut self, number: u64) -> Option<bool> {
        if self.child(number).is_some() {
            return None;
        }
        self.highest = self.highest.max(number);
        Some(self.begun.take_if(|b| b.number == number).is_some())
    }

    /// Whether the voters acknowledge nothing about `key` just now: it goes
    /// to another shard at a cut that is still to come.
    pub(crate) fn is_leaving(&self, key: &[u8; 32]) -> bool {
        self.begun()
            .is_some_and(|b| *key >= b.midpoint && self.child(b.number).is_none())
    }

    /// The split `number`, if it has begun and is not cut.
    pub(crate) fn to_cut(&self, number: u64) -> Option<&Begun> {
        let begun = self.begun().filter(|b| b.number == number)?;
        self.child(number).is_none().then_some(begun)
    }

    pub(crate) fn cut(&mut self, child: Child) {
        self.children.push(child);
    }

    /// Close split `number`. `false`, and no change, unless it is in progress
    /// and cut.
    pub(crate) fn end(&mut self, number: u64) -> bool {
        let Some(child) = self.children.iter_mut().find(|c| c.number == number) else {
            return false;
        };
        let ended = self.begun.take_if(|b| b.number == number).is_some();
        if ended {
            child.settled = Settled::default();
        }
        ended
    }
}

/// What the delta of a cut tells the nodes that apply it (its payload).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CutNote {
    /// The new shard.
    pub child: ShardId,
    /// The first key that is its own.
    pub start: [u8; 32],
    /// The first key behind its part.
    pub end: [u8; 32],
}

impl CutNote {
    /// The note of a cut or a birth.
    #[must_use]
    pub fn of(delta: &Delta) -> Option<Self> {
        postcard::from_bytes(&delta.payload.ciphertext).ok()
    }
}

/// What the delta of a join tells the nodes that apply it (its payload).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JoinNote {
    /// The shard whose rows this one takes.
    pub from: ShardId,
    /// The sequence in that one's log at which it gave them.
    pub cut: SequenceNumber,
}

impl JoinNote {
    /// The note of a join.
    #[must_use]
    pub fn of(delta: &Delta) -> Option<Self> {
        postcard::from_bytes(&delta.payload.ciphertext).ok()
    }
}
