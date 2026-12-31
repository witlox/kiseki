//! The states of this node's store that read pins need (`I-V4`, ADR-060 D4).

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant as Time};

use kiseki_common::ids::{CompositionId, NamespaceId, SequenceNumber, ShardId};
use kiseki_common::view_pin_kernel::DEFAULT_MAX_PIN_TTL_MS;
use kiseki_log::member_watch::READ_CONFIRMATION_MAX;
use kiseki_log::pins::{PinEntry, PinId};

use crate::composition::Composition;
use crate::naming::{NameToken, SealedName};
use crate::persistent::{
    is_in, Bound, CompositionStorage, Frozen, GivenPart, Instant, KeyRange, NamedRows,
    PersistentStoreError,
};
use crate::rights::JudgedBy;

type States = BTreeMap<SequenceNumber, Arc<dyn Frozen>>;

/// So long after this node first heard of a pin nobody reads by it any more, whatever its
/// shard says. A node that is cut off never hears of the end.
const LONGEST: Duration =
    Duration::from_millis(DEFAULT_MAX_PIN_TTL_MS).saturating_add(READ_CONFIRMATION_MAX);

#[derive(Default)]
struct OfShard {
    /// By the position that the store had applied the shard's log to.
    states: States,
    /// When this node first heard of each pin that is there.
    heard: HashMap<PinId, Time>,
}

impl OfShard {
    /// `pins` are the shard's now. The positions of those that somebody may read by.
    fn positions(&mut self, pins: &[PinEntry], now: Time) -> Vec<SequenceNumber> {
        let is_there = |id: &PinId| pins.iter().any(|pin| pin.asked.id == *id);
        self.heard.retain(|id, _| is_there(id));
        let counts = pins.iter().filter(|pin| {
            let since = *self.heard.entry(pin.asked.id).or_insert(now);
            now.saturating_duration_since(since) < LONGEST
        });
        counts.map(|pin| pin.position).collect()
    }
}

/// For each shard what its pins need.
#[derive(Default)]
pub struct PinnedStates(parking_lot::Mutex<HashMap<ShardId, OfShard>>);

impl std::fmt::Debug for PinnedStates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let states = self
            .0
            .lock()
            .values()
            .map(|of| of.states.len())
            .sum::<usize>();
        f.debug_tuple("PinnedStates").field(&states).finish()
    }
}

impl PinnedStates {
    /// The store as it was when the shard's log was applied up to `position`. `None`: this
    /// node was not there then, or did not get there by the log.
    #[must_use]
    pub fn at(&self, shard: ShardId, position: SequenceNumber) -> Option<Arc<dyn Frozen>> {
        self.0.lock().get(&shard)?.states.get(&position).cloned()
    }

    /// Whether a state of the shard is kept.
    pub(crate) fn any(&self, shard: ShardId) -> bool {
        let all = self.0.lock();
        all.get(&shard).is_some_and(|of| !of.states.is_empty())
    }

    /// These are the shard's pins now. The states that none of them needs go.
    pub(crate) fn keep(&self, shard: ShardId, pins: &[PinEntry], now: Time) {
        let mut all = self.0.lock();
        let Some(of) = all.get_mut(&shard) else {
            return;
        };
        let needed = of.positions(pins, now);
        of.states.retain(|at, _| needed.contains(at));
    }

    /// The shard is not here any more.
    pub(crate) fn forget(&self, shard: ShardId) {
        self.0.lock().remove(&shard);
    }

    /// The shard's hydrator is at `applied`. If one of the `pins` is there too, this keeps
    /// the state of `store`. Gives the position that the hydrator must not pass before it
    /// has asked again.
    ///
    /// # Errors
    /// A backend read failure. The hydrator has to stay where it is.
    pub(crate) fn hold(
        &self,
        shard: ShardId,
        applied: SequenceNumber,
        pins: &[PinEntry],
        now: Time,
        store: &dyn CompositionStorage,
    ) -> Result<Option<SequenceNumber>, PersistentStoreError> {
        let needed = match self.0.lock().entry(shard) {
            Entry::Vacant(_) if pins.is_empty() => return Ok(None),
            of => of.or_default().positions(pins, now),
        };
        if needed.contains(&applied) && self.at(shard, applied).is_none() {
            let state = store.freeze()?;
            // Only what the state says of itself counts: the rows of a shard that comes
            // from this one may be further here than its log.
            if state.applied(shard)? == Some(applied) {
                let mut all = self.0.lock();
                all.entry(shard).or_default().states.insert(applied, state);
            }
        }
        Ok(needed.into_iter().filter(|at| *at > applied).min())
    }
}

/// What one of the shards of a pin had.
struct Part {
    range: KeyRange,
    position: SequenceNumber,
    state: Arc<dyn Frozen>,
}

/// All that a pin's reads are answered from (ADR-060 D4): for each of its shards the state
/// at the position of its entry, and of that only the rows that the shard had.
pub struct PinnedView {
    parts: HashMap<ShardId, Part>,
    /// The namespace's own shard. If the namespace has a map and this shard is not in it,
    /// the pin has no entry there, and none of the namespace's objects or names is there. So
    /// what somebody had seen of it is nothing to judge by.
    own: ShardId,
}

impl std::fmt::Debug for PinnedView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = self.parts.iter();
        let at = at.map(|(shard, part)| (shard, part.position));
        f.debug_map().entries(at).finish()
    }
}

/// A row by which its shard says that `file` is what was named.
type Named = (CompositionId, Composition);

impl PinnedView {
    /// `entries` are the pin's, each with its shard, and `own` is the namespace's own shard.
    /// `None`: this node has not got the state of one of them.
    #[must_use]
    pub fn of(
        states: &PinnedStates,
        own: ShardId,
        entries: &[(ShardId, PinEntry)],
    ) -> Option<Self> {
        let part = |(shard, entry): &(ShardId, PinEntry)| {
            let part = Part {
                range: entry.range,
                position: entry.position,
                state: states.at(*shard, entry.position)?,
            };
            Some((*shard, part))
        };
        let parts = entries.iter().map(part).collect::<Option<_>>()?;
        Some(Self { parts, own })
    }

    /// Whether it has all of what `seen` says.
    ///
    /// # Errors
    /// A backend read or decode failure.
    pub fn has(&self, seen: &JudgedBy) -> Result<bool, PersistentStoreError> {
        let looked = self.whole(Vec::new(), seen)?;
        Ok(looked.behind.positions().is_empty())
    }

    /// The object as it was, and the name that led to it, sealed.
    ///
    /// # Errors
    /// A backend read or decode failure.
    pub fn object(
        &self,
        id: CompositionId,
    ) -> Result<Option<(Composition, Option<Bound>)>, PersistentStoreError> {
        for (shard, part) in &self.parts {
            let Some(row) = part.row(*shard, id)? else {
                continue;
            };
            let name = match part.state.name_of(id)? {
                Some((ns, token)) => part.state.named(ns, &token)?,
                None => None,
            };
            return Ok(Some((row, name)));
        }
        Ok(None)
    }

    pub(crate) fn rows_named(
        &self,
        ns: NamespaceId,
        names: &[NameToken],
        seen: &JudgedBy,
    ) -> Result<NamedRows, PersistentStoreError> {
        let rows = names.iter().map(|name| self.named(ns, name));
        self.whole(rows.collect::<Result<_, _>>()?, seen)
    }

    fn named(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<Named>, PersistentStoreError> {
        // All that is said of a name is in the shard that has its key (`I-V2`).
        let its = self
            .parts
            .iter()
            .find(|(_, part)| is_in(&name.0, &part.range));
        let Some((shard, part)) = its else {
            return Ok(None);
        };
        let Some(bound) = part.state.named(ns, name)? else {
            return Ok(None);
        };
        let row = part.row(*shard, bound.object)?;
        Ok(row.map(|row| (bound.file, row)))
    }

    pub(crate) fn rows_wanted(
        &self,
        ns: NamespaceId,
        wanted: &mut dyn FnMut(SealedName) -> bool,
        seen: &JudgedBy,
    ) -> Result<NamedRows, PersistentStoreError> {
        let mut rows = Vec::new();
        for (shard, part) in &self.parts {
            part.state.names(ns, &part.range, &mut |bound| {
                if let Some(row) = part.row(*shard, bound.object)? {
                    if wanted(bound.name) {
                        rows.push(Some((bound.file, row)));
                    }
                }
                Ok(())
            })?;
        }
        self.whole(rows, seen)
    }

    /// `rows`, and what they or `seen` were judged by that the pin has not got.
    fn whole(
        &self,
        rows: Vec<Option<Named>>,
        seen: &JudgedBy,
    ) -> Result<NamedRows, PersistentStoreError> {
        let shards: Vec<ShardId> = self.parts.keys().copied().collect();
        NamedRows::of(rows, seen, &shards, self)
    }
}

impl Part {
    /// The object's row, if it counts: the store has those of all shards, and of the others
    /// it had more or less than a pin has.
    fn row(
        &self,
        shard: ShardId,
        id: CompositionId,
    ) -> Result<Option<Composition>, PersistentStoreError> {
        let row = self.state.row(id)?;
        let its = row.filter(|(row, by)| *by == shard && is_in(&row.hashed_key, &self.range));
        Ok(its.map(|(row, _)| row))
    }
}

/// A shard without an entry is applied up to nowhere, but for the own one.
impl Instant for PinnedView {
    fn applied(
        &self,
        shard: ShardId,
    ) -> Result<(SequenceNumber, Option<SequenceNumber>), PersistentStoreError> {
        let at = match self.parts.get(&shard) {
            Some(part) => part.position,
            None if shard == self.own => SequenceNumber(u64::MAX),
            None => SequenceNumber(0),
        };
        Ok((at, None))
    }

    fn given(&self, shard: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError> {
        if let Some(part) = self.parts.get(&shard) {
            return part.state.given(shard);
        }
        // One that was merged away before the pin was made, and had nothing any more: each
        // state that has its rows says what became of them (ADR-034 §2b).
        for part in self.parts.values() {
            let given = part.state.given(shard)?;
            if given.iter().any(|g| g.is_whole() && g.at.is_some()) {
                return Ok(given);
            }
        }
        Ok(Vec::new())
    }

    fn gone(&self, shard: ShardId) -> Result<JudgedBy, PersistentStoreError> {
        let part = self.parts.get(&shard);
        part.map_or(Ok(JudgedBy::default()), |part| part.state.gone(shard))
    }
}

#[cfg(test)]
mod tests;
