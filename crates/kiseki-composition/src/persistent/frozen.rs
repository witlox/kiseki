//! A store as it was at one instant, for as long as somebody has it (ADR-060 D4).

use std::collections::HashMap;

use fjall::Readable as _;
use kiseki_common::ids::{CompositionId, NamespaceId, SequenceNumber, ShardId};
use kiseki_common::shard_range::key_in_shard_range_bytes32;

use super::encoding::{decode_composition, decode_name_key, decode_name_row, name_key, NameRow};
use super::fjall::{shard_from_bytes, FrozenKeyspaces, InSnapshot};
use super::storage::{GivenPart, Instant, NameRowKey};
use super::PersistentStoreError;
use crate::composition::Composition;
use crate::naming::{NameToken, SealedName};
use crate::rights::JudgedBy;

type Read<T> = Result<T, PersistentStoreError>;

/// Where the keys of a shard begin and end.
pub type KeyRange = ([u8; 32], [u8; 32]);

/// Whether the shard with this range has the key.
pub(crate) fn is_in(key: &[u8; 32], (start, end): &KeyRange) -> bool {
    key_in_shard_range_bytes32(key, start, end)
}

/// What a name led to: its object, its file and the sealed name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    /// The name.
    pub name: SealedName,
    /// Its object.
    pub object: CompositionId,
    /// Its file.
    pub file: CompositionId,
}

/// All rows of a store at one instant, of all shards that it had. Nothing that the
/// store learns later is in it.
pub trait Frozen: Send + Sync {
    /// The object's row, and the shard whose log last wrote it. A row that no log wrote
    /// is none.
    ///
    /// # Errors
    /// A backend read or decode failure, as in all of these.
    fn row(&self, id: CompositionId) -> Read<Option<(Composition, ShardId)>>;

    /// All rows, one after the other, also those that no log wrote.
    fn rows(&self, each: &mut dyn FnMut(&Composition)) -> Read<()>;

    /// At most so many rows, by their ids, from the one behind `after`, each with the shard as in
    /// [`Self::row`]. Also those that no log wrote.
    fn rows_after(
        &self,
        after: Option<CompositionId>,
        at_most: usize,
    ) -> Read<Vec<(Composition, Option<ShardId>)>>;

    /// The name that led to the object.
    fn name_of(&self, id: CompositionId) -> Read<Option<(NamespaceId, NameToken)>>;

    /// What the name led to.
    fn named(&self, ns: NamespaceId, name: &NameToken) -> Read<Option<Bound>>;

    /// The namespace's names whose tokens are in the range, each once, in no useful order.
    fn names(
        &self,
        ns: NamespaceId,
        range: &KeyRange,
        each: &mut dyn FnMut(Bound) -> Read<()>,
    ) -> Read<()>;

    /// Up to where the shard's log was applied. `None`: its rows were not the fold of its
    /// log up to there, but of more.
    fn applied(&self, shard: ShardId) -> Read<Option<SequenceNumber>>;

    /// The parts that the shard had given away.
    fn given(&self, shard: ShardId) -> Read<Vec<GivenPart>>;

    /// What the removals of the shard's directories were judged by.
    fn gone(&self, shard: ShardId) -> Read<JudgedBy>;
}

fn at((applied, cut): (SequenceNumber, Option<SequenceNumber>)) -> Option<SequenceNumber> {
    cut.is_none_or(|cut| cut <= applied).then_some(applied)
}

/// The embedded database keeps what the snapshot sees.
pub(super) struct FrozenFjall {
    pub(super) snap: fjall::Snapshot,
    pub(super) of: FrozenKeyspaces,
}

impl FrozenFjall {
    fn state(&self) -> InSnapshot<'_> {
        InSnapshot {
            snap: &self.snap,
            meta: &self.of.meta,
        }
    }
}

impl Frozen for FrozenFjall {
    fn row(&self, id: CompositionId) -> Read<Option<(Composition, ShardId)>> {
        let Some(owner) = self.snap.get(&self.of.owner_rev, id.0.as_bytes())? else {
            return Ok(None);
        };
        let Some(row) = self.snap.get(&self.of.comps, id.0.as_bytes())? else {
            return Ok(None);
        };
        Ok(Some((decode_composition(&row)?, shard_from_bytes(&owner)?)))
    }

    fn rows(&self, each: &mut dyn FnMut(&Composition)) -> Read<()> {
        for entry in self.snap.iter(&self.of.comps) {
            each(&decode_composition(&entry.into_inner()?.1)?);
        }
        Ok(())
    }

    fn rows_after(
        &self,
        after: Option<CompositionId>,
        at_most: usize,
    ) -> Read<Vec<(Composition, Option<ShardId>)>> {
        use std::ops::Bound::{Excluded, Unbounded};
        let from = after.map_or(Unbounded, |after| Excluded(after.0.as_bytes().to_vec()));
        let rows = self
            .snap
            .range::<Vec<u8>, _>(&self.of.comps, (from, Unbounded));
        let row = |entry: fjall::Guard| {
            let (id, row) = entry.into_inner()?;
            let owner = self.snap.get(&self.of.owner_rev, &id)?;
            let owner = owner.map(|shard| shard_from_bytes(&shard)).transpose()?;
            Ok((decode_composition(&row)?, owner))
        };
        rows.take(at_most).map(row).collect()
    }

    fn name_of(&self, id: CompositionId) -> Read<Option<(NamespaceId, NameToken)>> {
        let key = self.snap.get(&self.of.names_rev, id.0.as_bytes())?;
        key.map(|key| decode_name_key(&key)).transpose()
    }

    fn named(&self, ns: NamespaceId, name: &NameToken) -> Read<Option<Bound>> {
        let row = self.snap.get(&self.of.names, name_key(ns, name))?;
        row.map(|row| Ok(bound(*name, decode_name_row(&row)?)))
            .transpose()
    }

    fn names(
        &self,
        ns: NamespaceId,
        range: &KeyRange,
        each: &mut dyn FnMut(Bound) -> Read<()>,
    ) -> Read<()> {
        // The end is one too many, unless it is the last there is.
        let from = name_key(ns, &NameToken(range.0));
        let to = name_key(ns, &NameToken(range.1));
        for entry in self.snap.range(&self.of.names, from..=to) {
            let (key, row) = entry.into_inner()?;
            let (_, token) = decode_name_key(&key)?;
            if is_in(&token.0, range) {
                each(bound(token, decode_name_row(&row)?))?;
            }
        }
        Ok(())
    }

    fn applied(&self, shard: ShardId) -> Read<Option<SequenceNumber>> {
        Ok(at(self.state().applied(shard)?))
    }

    fn given(&self, shard: ShardId) -> Read<Vec<GivenPart>> {
        self.state().given(shard)
    }

    fn gone(&self, shard: ShardId) -> Read<JudgedBy> {
        self.state().gone(shard)
    }
}

fn bound(token: NameToken, NameRow { id, file, sealed }: NameRow) -> Bound {
    Bound {
        name: SealedName { token, sealed },
        object: id,
        file,
    }
}

/// A copy of a store in memory.
pub(super) struct FrozenMemory {
    pub(super) rows: HashMap<CompositionId, Composition>,
    pub(super) owner: HashMap<CompositionId, ShardId>,
    pub(super) names: HashMap<NameRowKey, NameRow>,
    pub(super) names_of: HashMap<CompositionId, NameRowKey>,
    pub(super) applied: HashMap<ShardId, SequenceNumber>,
    pub(super) base_from: HashMap<ShardId, SequenceNumber>,
    pub(super) given: HashMap<ShardId, Vec<GivenPart>>,
    pub(super) gone: HashMap<ShardId, JudgedBy>,
}

impl Frozen for FrozenMemory {
    fn row(&self, id: CompositionId) -> Read<Option<(Composition, ShardId)>> {
        let row = self.rows.get(&id).cloned();
        Ok(row.zip(self.owner.get(&id).copied()))
    }

    fn rows(&self, each: &mut dyn FnMut(&Composition)) -> Read<()> {
        self.rows.values().for_each(each);
        Ok(())
    }

    fn rows_after(
        &self,
        after: Option<CompositionId>,
        at_most: usize,
    ) -> Read<Vec<(Composition, Option<ShardId>)>> {
        let behind = |id: &&CompositionId| after.is_none_or(|after| id.0 > after.0);
        let mut ids: Vec<_> = self.rows.keys().filter(behind).collect();
        ids.sort_unstable_by_key(|id| id.0);
        let row = |id: &CompositionId| (self.rows[id].clone(), self.owner.get(id).copied());
        Ok(ids.into_iter().take(at_most).map(row).collect())
    }

    fn name_of(&self, id: CompositionId) -> Read<Option<(NamespaceId, NameToken)>> {
        Ok(self.names_of.get(&id).copied())
    }

    fn named(&self, ns: NamespaceId, name: &NameToken) -> Read<Option<Bound>> {
        let row = self.names.get(&(ns, *name)).cloned();
        Ok(row.map(|row| bound(*name, row)))
    }

    fn names(
        &self,
        ns: NamespaceId,
        range: &KeyRange,
        each: &mut dyn FnMut(Bound) -> Read<()>,
    ) -> Read<()> {
        let theirs = |(n, token): &NameRowKey| *n == ns && is_in(&token.0, range);
        for ((_, token), row) in self.names.iter().filter(|(key, _)| theirs(key)) {
            each(bound(*token, row.clone()))?;
        }
        Ok(())
    }

    fn applied(&self, shard: ShardId) -> Read<Option<SequenceNumber>> {
        let applied = self.applied.get(&shard).copied();
        let cut = self.base_from.get(&shard).copied();
        Ok(at((applied.unwrap_or(SequenceNumber(0)), cut)))
    }

    fn given(&self, shard: ShardId) -> Read<Vec<GivenPart>> {
        Ok(self.given.get(&shard).cloned().unwrap_or_default())
    }

    fn gone(&self, shard: ShardId) -> Read<JudgedBy> {
        Ok(self.gone.get(&shard).cloned().unwrap_or_default())
    }
}
