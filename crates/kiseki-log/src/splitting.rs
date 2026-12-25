//! What a shard's log knows of its splits (ADR-033 §3a).
//!
//! The log of the shard S that is split decides the split. A *begin* names it,
//! a *cut* gives the upper half away at one sequence of S's log, and an *end*
//! closes it. Before the cut an *abort* takes it back. The log of the new
//! shard N opens with the *birth*, which continues S's sequences.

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

/// A split that a shard comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Born {
    /// The shard that was split.
    pub of: ShardId,
    /// The cut's sequence in that shard's log.
    pub cut: SequenceNumber,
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

    /// The part that split `number` gave away, once it is cut.
    #[must_use]
    pub fn child(&self, number: u64) -> Option<&Child> {
        self.children.iter().find(|c| c.number == number)
    }

    /// The part that is to be the new shard `shard`, while its split is not
    /// over. Afterwards it lacks what a birth has to know.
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
