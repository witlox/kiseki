//! Read pins of a shard (`I-V4`, ADR-060): what its replicated state knows of them, how old
//! they are, and what they keep.

mod desk;
pub(crate) use desk::{PinDesk, ReleaseDesk};

use std::collections::BTreeMap;

use kiseki_common::ids::{ChunkId, NamespaceId, OrgId, SequenceNumber, ShardId};
use kiseki_common::view_pin_kernel::{
    clamp_pin_ttl_ms, is_pin_expired, pin_keeps_dropped, pin_protects_sequence,
    DEFAULT_MAX_PIN_TTL_MS,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// So many pins a shard has at most.
pub const MOST_PINS: usize = 1024;
/// How often the leader adds to the age of the pins.
pub const AGE_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// A node that is cut off may answer by a pin so long after its end: as long as its last
/// confirmation holds.
#[allow(clippy::cast_possible_truncation)] // 10 000
const LINGERS_MS: u64 = crate::member_watch::READ_CONFIRMATION_MAX.as_millis() as u64;

/// The id of a pin. Who knows it, and is of its tenant, can use it.
pub type PinId = Uuid;

/// A pin that is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedPin {
    /// Its id, made for this request.
    pub id: PinId,
    /// Whose it is.
    pub tenant: OrgId,
    /// What it is for.
    pub namespace: NamespaceId,
    /// How long it is to hold.
    pub ttl_ms: u64,
}

/// What a node asks a shard's leader about pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PinCall {
    /// Make one. It has every write that was acknowledged before.
    Make(AskedPin),
    /// End one. If it is not there, or another tenant's, nothing happens, and it is not said.
    Release {
        /// Whose it is.
        tenant: OrgId,
        /// Which.
        id: PinId,
    },
    /// Which are there now.
    Look,
}

/// The leader's answer to a [`PinCall`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PinAnswer {
    /// The pin. `None`: there is no room for it.
    Made(Option<PinEntry>),
    /// It is not there any more.
    Released,
    /// The ids of all that were there at some time since the question.
    There(Vec<PinId>),
}

/// A pin in a shard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinEntry {
    /// As it was asked for, but not longer than a pin may hold.
    pub asked: AskedPin,
    /// It keeps the prefix of the shard's log up to here readable.
    pub position: SequenceNumber,
    /// The shard's key range then.
    pub range: ([u8; 32], [u8; 32]),
    /// The shards that rows of this one came from by then.
    pub born_of: Vec<ShardId>,
}

/// What a shard has of a pin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Live {
    pin: PinEntry,
    /// The index of the entry in the shard's Raft log.
    index: u64,
    age: Age,
}

/// Counted by the leader's clock, and only up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Age {
    /// The first addition covers time from before it began to count.
    counts: bool,
    ms: u64,
}

impl Age {
    pub(crate) fn add(&mut self, ms: u64) {
        if std::mem::replace(&mut self.counts, true) {
            self.ms = self.ms.saturating_add(ms);
        }
    }

    pub(crate) const fn is_over(self, ttl_ms: u64) -> bool {
        is_pin_expired(0, ttl_ms, self.ms)
    }

    pub(crate) const fn ms(self) -> u64 {
        self.ms
    }

    /// The same age, for somebody whose clock has run for some time already.
    pub(crate) const fn counted_by_another(self) -> Self {
        Self {
            counts: false,
            ..self
        }
    }
}

/// The pins of a shard. Replicated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pins {
    live: BTreeMap<PinId, Live>,
    /// Positions of pins that ended a moment ago, the oldest end first. One that ended before
    /// another at the same position or a lower one is left out: that one lingers for it.
    ended: Vec<(SequenceNumber, Age)>,
    /// How many additions to the ages there were.
    additions: u64,
    /// The chunks whose rows lost their last reference while there was a pin, and the index of
    /// the entry in the Raft log that took it.
    dropped: BTreeMap<(Uuid, [u8; 32]), u64>,
}

fn key_of((tenant, chunk): &(OrgId, ChunkId)) -> (Uuid, [u8; 32]) {
    (tenant.0, chunk.0)
}

impl Pins {
    /// Make a pin. The same one again is the same. `None`: there is no room for it.
    pub(crate) fn make(
        &mut self,
        asked: AskedPin,
        at: impl FnOnce() -> (SequenceNumber, ([u8; 32], [u8; 32]), Vec<ShardId>),
        index: u64,
    ) -> Option<PinEntry> {
        if let Some(there) = self.live.get(&asked.id) {
            return (there.pin.asked.tenant == asked.tenant).then(|| there.pin.clone());
        }
        let of_tenant = self
            .live
            .values()
            .filter(|p| p.pin.asked.tenant == asked.tenant);
        // As many as are still free with it.
        let free = MOST_PINS.checked_sub(self.live.len() + 1)?;
        if of_tenant.count() + 1 > free {
            return None;
        }
        let (position, range, born_of) = at();
        let pin = PinEntry {
            asked: AskedPin {
                ttl_ms: clamp_pin_ttl_ms(asked.ttl_ms, DEFAULT_MAX_PIN_TTL_MS),
                ..asked
            },
            position,
            range,
            born_of,
        };
        let live = Live {
            pin: pin.clone(),
            index,
            age: Age::default(),
        };
        self.live.insert(asked.id, live);
        Some(pin)
    }

    /// Whether `tenant` has the pin.
    pub(crate) fn has(&self, (tenant, id): &(OrgId, PinId)) -> bool {
        let pin = self.live.get(id);
        pin.is_some_and(|p| p.pin.asked.tenant == *tenant)
    }

    /// These pins end now, each if its tenant has it. Gives the chunks that nothing keeps any
    /// more.
    pub(crate) fn release(&mut self, which: &[(OrgId, PinId)]) -> Vec<(OrgId, ChunkId)> {
        let theirs = which.iter().filter(|pin| self.has(pin));
        let theirs: Vec<_> = theirs.map(|(_, id)| *id).collect();
        self.end(&theirs)
    }

    /// `ms` have passed since the addition number `after`. If that was not the last one, somebody
    /// has counted this time already. Gives the chunks that nothing keeps any more.
    pub(crate) fn add_to_ages(&mut self, after: u64, ms: u64) -> Vec<(OrgId, ChunkId)> {
        if after != self.additions {
            return Vec::new();
        }
        self.additions += 1;
        for (_, age) in &mut self.ended {
            age.add(ms);
        }
        self.ended.retain(|(_, age)| !age.is_over(LINGERS_MS));
        for pin in self.live.values_mut() {
            pin.age.add(ms);
        }
        let over = self.live.values().filter(|p| p.is_over());
        let over: Vec<_> = over.map(|p| p.pin.asked.id).collect();
        self.end(&over)
    }

    fn oldest(&self) -> Option<&Live> {
        self.live.values().min_by_key(|pin| pin.index)
    }

    /// Gives the chunks that nothing keeps any more.
    fn end(&mut self, ids: &[PinId]) -> Vec<(OrgId, ChunkId)> {
        let oldest = self.oldest().map(|pin| pin.index);
        for id in ids {
            if let Some(Live { pin, .. }) = self.live.remove(id) {
                self.ended.retain(|(position, _)| *position < pin.position);
                self.ended.push((pin.position, Age::default()));
            }
        }
        // Whatever a later one keeps, the oldest keeps too. So as long as it is there, there
        // is nothing to look for among all that was dropped.
        if self.oldest().map(|pin| pin.index) == oldest {
            return Vec::new();
        }
        self.let_go()
    }

    /// Those of the dropped chunks that no pin keeps.
    fn let_go(&mut self) -> Vec<(OrgId, ChunkId)> {
        let oldest = self.oldest().cloned();
        let mut free = Vec::new();
        self.dropped.retain(|chunk, at| {
            let kept = oldest.as_ref().is_some_and(|pin| pin.keeps(*at));
            if !kept {
                free.push((OrgId(chunk.0), ChunkId(chunk.1)));
            }
            kept
        });
        free
    }

    /// The row of `chunk` lost its last reference by the entry `index`. Whether a pin keeps it.
    pub(crate) fn dropped(&mut self, chunk: (OrgId, ChunkId), index: u64) -> bool {
        let kept = self.oldest().is_some_and(|pin| pin.keeps(index));
        if kept {
            self.dropped.insert(key_of(&chunk), index);
        }
        kept
    }

    /// The row of `chunk` has references again.
    pub(crate) fn revived(&mut self, chunk: &(OrgId, ChunkId)) {
        self.dropped.remove(&key_of(chunk));
    }

    /// Whether a pin keeps this chunk, whose row has no reference.
    pub(crate) fn keep(&self, chunk: &(OrgId, ChunkId)) -> bool {
        self.dropped.contains_key(&key_of(chunk))
    }

    /// How far the log may be pruned that everybody else is done with up to `boundary`: a pin
    /// is a consumer that has come to its position.
    pub(crate) fn bound(&self, boundary: SequenceNumber) -> SequenceNumber {
        let live = self.live.values().map(|p| p.pin.position);
        let ended = self.ended.iter().map(|(position, _)| *position);
        live.chain(ended).fold(boundary, |boundary, position| {
            if pin_protects_sequence(position.0, false, boundary.0) {
                boundary
            } else {
                position
            }
        })
    }

    /// The lowest position that a pin holds, or held a moment ago.
    pub(crate) fn lowest(&self) -> Option<SequenceNumber> {
        let live = self.live.values().map(|p| p.pin.position);
        live.chain(self.ended.iter().map(|(position, _)| *position))
            .min()
    }

    /// The pin, if it is there.
    #[must_use]
    pub fn get(&self, id: &PinId) -> Option<&PinEntry> {
        Some(&self.live.get(id)?.pin)
    }

    /// All that are there.
    pub fn iter(&self) -> impl Iterator<Item = &PinEntry> {
        self.live.values().map(|p| &p.pin)
    }

    /// The number of the last addition, if there is anything to count.
    pub(crate) fn counting(&self) -> Option<u64> {
        let any = !self.live.is_empty() || !self.ended.is_empty();
        any.then_some(self.additions)
    }
}

impl Live {
    fn is_over(&self) -> bool {
        self.age.is_over(self.pin.asked.ttl_ms)
    }

    /// Whether it keeps what lost its last reference by the entry `index`.
    fn keeps(&self, index: u64) -> bool {
        pin_keeps_dropped(self.index, self.is_over(), index)
    }
}

#[cfg(test)]
#[path = "pins_tests.rs"]
mod tests;
