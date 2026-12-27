//! Rights lists in the log and in a row (`I-Acc7`, `I-Acc8`; ADR-059 D5, D7).
//!
//! A delta that says something about rights has a [`RightsNote`] behind the
//! rest of its payload. The payload is sealed as a whole; the row has the
//! list sealed by itself ([`SealedRights`]).

use kiseki_common::ids::{SequenceNumber, ShardId};
use kiseki_common::rights::Entry;
use serde::{Deserialize, Serialize};

use crate::naming::NameKey;
use crate::sealing::DeltaCodecError;

/// How many entries a list may have.
pub const MAX_ENTRIES: usize = 64;
/// How many bytes a list may have as it is stored.
pub const MAX_BYTES: usize = 8 * 1024;

const LIST_VERSION: u8 = 1;
const NOTE_VERSION: u8 = 1;

/// What is wrong with a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ListError {
    /// It has more than [`MAX_ENTRIES`] or [`MAX_BYTES`].
    #[error("a rights list has at most {MAX_ENTRIES} entries and {MAX_BYTES} bytes")]
    TooLarge,
    /// This version cannot read it. It may have an entry that denies, so it must
    /// not be taken for an empty one, nor read in part.
    #[error("a rights list that this version cannot read")]
    Unreadable,
}

/// A list as it is stored: a version and the entries.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredList(Vec<u8>);

/// It names whom it is for (`I-Acc8`).
impl std::fmt::Debug for StoredList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoredList(<sealed>)")
    }
}

impl StoredList {
    /// `entries`, to be stored.
    ///
    /// # Errors
    /// `TooLarge`.
    pub fn of(entries: &[Entry]) -> Result<Self, ListError> {
        if entries.len() > MAX_ENTRIES {
            return Err(ListError::TooLarge);
        }
        let out = postcard::to_extend(entries, vec![LIST_VERSION]);
        match out {
            Ok(out) if out.len() <= MAX_BYTES => Ok(Self(out)),
            _ => Err(ListError::TooLarge),
        }
    }

    /// The entries, all of them.
    ///
    /// # Errors
    /// `Unreadable`.
    pub fn entries(&self) -> Result<Vec<Entry>, ListError> {
        match self.0.split_first() {
            Some((&LIST_VERSION, entries)) => match postcard::take_from_bytes(entries) {
                Ok((entries, [])) => Ok(entries),
                _ => Err(ListError::Unreadable),
            },
            _ => Err(ListError::Unreadable),
        }
    }
}

/// A list in a row. It belongs to the file, and each version of a file is an
/// object of its own. So it says which entry of the log set it and is sealed
/// for that, and goes from one object to the next as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedRights {
    set_by: uuid::Uuid,
    sealed: Vec<u8>,
}

impl SealedRights {
    /// `list`, set by the Create of the object `set_by`, or the change with
    /// that id.
    ///
    /// # Errors
    /// Sealing failed.
    pub fn seal(
        list: &StoredList,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, DeltaCodecError> {
        Ok(Self {
            set_by,
            sealed: key.seal_rights(set_by, &list.0)?,
        })
    }

    /// Which entry of the log set it. Alike on every node, unlike the sealed
    /// bytes.
    #[must_use]
    pub fn set_by(&self) -> uuid::Uuid {
        self.set_by
    }

    /// The list.
    ///
    /// # Errors
    /// `Undecryptable` if it was not sealed under this key.
    pub fn open(&self, key: &dyn NameKey) -> Result<StoredList, DeltaCodecError> {
        key.open_rights(self.set_by, &self.sealed).map(StoredList)
    }
}

/// Up to where each shard's log had to be applied when a request was judged: the
/// answers of its barrier (ADR-059 D7). Whoever judges by the row that the request
/// made has to have applied as much.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<(ShardId, SequenceNumber)>")]
pub struct JudgedBy(Vec<(ShardId, SequenceNumber)>);

impl From<Vec<(ShardId, SequenceNumber)>> for JudgedBy {
    fn from(positions: Vec<(ShardId, SequenceNumber)>) -> Self {
        Self::of(positions)
    }
}

impl JudgedBy {
    /// One position for each shard, the highest.
    #[must_use]
    pub fn of(positions: impl IntoIterator<Item = (ShardId, SequenceNumber)>) -> Self {
        let mut all = Self::default();
        for (shard, at) in positions {
            all.add(shard, at);
        }
        all
    }

    /// The positions, in the order of the shards.
    #[must_use]
    pub fn positions(&self) -> &[(ShardId, SequenceNumber)] {
        &self.0
    }

    fn add(&mut self, shard: ShardId, at: SequenceNumber) {
        match self.0.binary_search_by_key(&shard.0, |(s, _)| s.0) {
            Ok(i) => self.0[i].1 = self.0[i].1.max(at),
            Err(i) => self.0.insert(i, (shard, at)),
        }
    }

    /// The highest of both. A later delta may have been judged earlier.
    pub(crate) fn and(&mut self, other: &Self) {
        for (shard, at) in &other.0 {
            self.add(*shard, *at);
        }
    }
}

/// What a delta says about rights.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RightsNote {
    /// The list that the object gets, if it is one that gets the delta's. The
    /// log decides that: what is there has its own.
    pub list: Option<StoredList>,
    /// In a change of rights: which entry of the log set the list that this one
    /// was made from ([`SealedRights::set_by`]). If the file has another one by
    /// now, the change does nothing: it would take back what its maker did not
    /// know of, and give a right back that was taken away.
    pub replaces: Option<uuid::Uuid>,
    /// What the request was judged by.
    pub judged_by: JudgedBy,
}

/// The note is not of a version that this node knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnknownNote;

impl RightsNote {
    /// Put it behind the rest of `payload`, which has to be complete: in a
    /// Create that does not say what it makes, the note would be read as that.
    /// If it says nothing, nothing is put there.
    ///
    /// # Errors
    /// `CompositionError::Storage` if it cannot be encoded.
    pub(crate) fn append_to(&self, payload: &mut Vec<u8>) -> Result<(), crate::CompositionError> {
        if *self == Self::default() {
            return Ok(());
        }
        let note =
            postcard::to_stdvec(self).map_err(crate::persistent::PersistentStoreError::from)?;
        payload.push(NOTE_VERSION);
        payload.extend_from_slice(&note);
        Ok(())
    }

    /// What is behind the rest of a payload. Nothing says nothing.
    pub(crate) fn read(rest: &[u8]) -> Result<Self, UnknownNote> {
        match rest.split_first() {
            None => Ok(Self::default()),
            Some((&NOTE_VERSION, note)) => match postcard::take_from_bytes(note) {
                Ok((note, [])) => Ok(note),
                _ => Err(UnknownNote),
            },
            Some(_) => Err(UnknownNote),
        }
    }
}

#[cfg(test)]
mod tests {
    use kiseki_common::rights::{AppliesTo, Right, Rights, Who};

    use super::*;
    use crate::naming::testing::key;

    fn entry(allow: bool) -> Entry {
        Entry {
            who: Who::Every,
            allow,
            rights: Rights::of(&[Right::Read]),
            applies_to: AppliesTo::ITSELF,
        }
    }

    #[test]
    fn a_list_is_read_whole_or_not_at_all() {
        let entries = vec![entry(false), entry(true)];
        let list = StoredList::of(&entries).unwrap();
        assert_eq!(list.entries().unwrap(), entries);

        let mut newer = list.clone();
        newer.0[0] += 1;
        let mut longer = list.clone();
        longer.0.push(0);
        let mut shorter = list;
        shorter.0.pop();
        for list in [newer, longer, shorter, StoredList(vec![])] {
            assert_eq!(list.entries(), Err(ListError::Unreadable));
        }
    }

    #[test]
    fn a_list_has_a_limit() {
        assert!(StoredList::of(&vec![entry(true); MAX_ENTRIES]).is_ok());
        let one_more = vec![entry(true); MAX_ENTRIES + 1];
        assert_eq!(StoredList::of(&one_more), Err(ListError::TooLarge));
        let long = Entry {
            who: Who::Group {
                issuer: String::new(),
                name: "g".repeat(MAX_BYTES),
            },
            ..entry(true)
        };
        assert_eq!(StoredList::of(&[long]), Err(ListError::TooLarge));
    }

    #[test]
    fn a_sealed_list_opens_for_whoever_has_the_key() {
        let list = StoredList::of(&[entry(true)]).unwrap();
        let id = uuid::Uuid::from_u128(1);
        let sealed = SealedRights::seal(&list, id, &key()).unwrap();
        assert_eq!(sealed.clone().open(&key()).unwrap(), list);
        let other = crate::naming::testing::key_from([1; 32]);
        assert!(sealed.open(&other).is_err());
        assert!(!format!("{list:?}").contains("Every"));
    }

    #[test]
    fn a_note_that_is_not_known_is_not_nothing() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let at = SequenceNumber;
        let note = RightsNote {
            list: Some(StoredList::of(&[entry(true)]).unwrap()),
            replaces: None,
            judged_by: JudgedBy::of([(shard(2), at(5)), (shard(1), at(9)), (shard(2), at(3))]),
        };
        assert_eq!(
            note.judged_by.positions(),
            [(shard(1), at(9)), (shard(2), at(5))]
        );
        let mut bytes = Vec::new();
        note.append_to(&mut bytes).unwrap();
        assert_eq!(RightsNote::read(&bytes), Ok(note));
        assert_eq!(RightsNote::read(&[]), Ok(RightsNote::default()));

        assert_eq!(
            RightsNote::read(&bytes[..bytes.len() - 1]),
            Err(UnknownNote)
        );
        bytes.push(0);
        assert_eq!(RightsNote::read(&bytes), Err(UnknownNote));
        bytes[0] += 1;
        assert_eq!(RightsNote::read(&bytes), Err(UnknownNote));
    }
}
