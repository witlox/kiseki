//! Rights lists in the log and in a row (`I-Acc7`, `I-Acc8`; ADR-059 D5, D7).
//!
//! A delta that says something about rights has a [`RightsNote`] behind the
//! rest of its payload. The payload is sealed as a whole; the row has the
//! list sealed by itself ([`SealedRights`]).

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId, SequenceNumber, ShardId};
use kiseki_common::rights::{
    made_by, of_new_namespace, Entry, Identity, NamespaceRights, TenantRights,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::naming::NameKey;
use crate::sealing::DeltaCodecError;

/// How many entries a list may have.
pub const MAX_ENTRIES: usize = 64;
/// How many bytes a list may have as it is stored.
pub const MAX_BYTES: usize = 8 * 1024;

/// Longer than a provider makes an issuer or a subject. `OpenID` Connect allows a
/// subject 255 bytes.
const LONG_NAME: usize = 255;

/// A maker whose entry takes the most room.
fn long_name() -> Identity {
    Identity {
        issuer: format!("https://{}", "i".repeat(LONG_NAME)),
        subject: "s".repeat(LONG_NAME),
        groups: Vec::new().into(),
    }
}

const LIST_VERSION: u8 = 1;
const NOTE_VERSION: u8 = 1;
/// Before a note: 16 bytes of [`RightsNote::over`] follow.
const NOTE_OVER: u8 = 2;
/// Before a note: see [`RightsNote::at_ms`].
const NOTE_AT: u8 = 3;
/// Before a note: see [`RightsNote::stays`].
const NOTE_STAYS: u8 = 4;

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

    /// Whether what is made under `list` has room for its maker's entry. Without
    /// that, nobody could make anything there.
    #[must_use]
    pub fn leaves_room(list: &[Entry]) -> bool {
        Self::of(&made_by(Some(&long_name()), list, true)).is_ok()
    }

    /// Whether a new namespace that gets `beside` has room for the entry of its maker,
    /// and what is made in it for that of another.
    #[must_use]
    pub fn leaves_room_in_new(beside: &[Entry]) -> bool {
        // Somebody else than whoever makes a file there: two entries, not one.
        let mut maker = long_name();
        maker.subject.replace_range(..1, "n");
        let list = of_new_namespace(Some(&maker), beside.to_vec());
        Self::of(&list).is_ok() && Self::leaves_room(&list)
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

/// How many bytes a record of the control plane may have before it is sealed: two
/// lists, or a list and a policy (ADR-059 D5, D9).
pub const MAX_RECORD_BYTES: usize = 40 * 1024;

const RECORD_VERSION: u8 = 1;

/// Why there is no record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// See [`ListError`].
    #[error(transparent)]
    List(#[from] ListError),
    /// The tenant's key cannot be had, or is not the one that it is sealed under.
    #[error(transparent)]
    Key(#[from] DeltaCodecError),
}

/// Rights that the control plane keeps for a namespace or a tenant (ADR-059 D8).
/// The record says inside whose it is, so that one put in another's place is not
/// read as that one's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedRecord(SealedRights);

impl SealedRecord {
    /// The rights of `namespace`, set by the change `set_by`.
    ///
    /// # Errors
    /// Too large, or sealing failed.
    pub fn of_namespace(
        namespace: NamespaceId,
        rights: &NamespaceRights,
        judged_by: &JudgedBy,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        Self::seal((b'N', namespace.0), &(rights, judged_by), set_by, key)
    }

    /// The settings of `tenant`, set by the change `set_by`.
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_tenant(
        tenant: OrgId,
        rights: &TenantRights,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        Self::seal((b'T', tenant.0), rights, set_by, key)
    }

    /// What `namespace` is called. The change `set_by` made it.
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_name(
        namespace: NamespaceId,
        name: &str,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        Self::seal((b'C', namespace.0), &name, set_by, key)
    }

    /// The identity providers of `tenant` (ADR-059 D2), which this crate does not look
    /// into. The change `set_by` made them so.
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_providers(
        tenant: OrgId,
        providers: &impl Serialize,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        Self::seal((b'P', tenant.0), providers, set_by, key)
    }

    /// A service of `tenant` that people get Kerberos tickets for, with its keys (ADR-059 D3),
    /// which this crate does not look into either.
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_service(
        tenant: OrgId,
        service: &impl Serialize,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        Self::seal((b'K', tenant.0), service, set_by, key)
    }

    /// What it says, if it is a service of `tenant`.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_service<T: serde::de::DeserializeOwned>(
        &self,
        tenant: OrgId,
        key: &dyn NameKey,
    ) -> Result<T, RecordError> {
        self.open((b'K', tenant.0), key)
    }

    /// Who made a change in `tenant`, for its audit log (ADR-059 D10).
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_whoever(
        tenant: OrgId,
        who: &Identity,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        // The groups are why they may, and may be many.
        let who = (&who.issuer, &who.subject);
        Self::seal((b'W', tenant.0), &who, set_by, key)
    }

    /// Issuer and subject of whoever it names, if it is `tenant`'s.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_whoever(
        &self,
        tenant: OrgId,
        key: &dyn NameKey,
    ) -> Result<(String, String), RecordError> {
        self.open((b'W', tenant.0), key)
    }

    /// What the object of `upload` is going to be called and who began the upload, for another
    /// node of the cluster (GH #716).
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_upload(
        upload: uuid::Uuid,
        name: &str,
        by: Option<&Identity>,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        let by = by.map(|by| (&by.issuer, &by.subject));
        Self::seal((b'U', upload), &(name, by), upload, key)
    }

    /// The name, and issuer and subject of whoever began it, if they had an identity.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_upload(
        &self,
        upload: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<(String, Option<(String, String)>), RecordError> {
        self.open((b'U', upload), key)
    }

    /// What the Create of the object of `upload` says of rights, for the node that makes it
    /// (GH #716): the list and what the request was judged by. The rest of a note is not for a
    /// Create, or that node adds it.
    ///
    /// # Errors
    /// As [`Self::of_namespace`].
    pub fn of_note(
        upload: uuid::Uuid,
        note: &RightsNote,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        Self::seal((b'J', upload), note, upload, key)
    }

    /// What it says, if it is for the object of `upload`.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_note(
        &self,
        upload: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<RightsNote, RecordError> {
        self.open((b'J', upload), key)
    }

    /// Which change set it.
    #[must_use]
    pub fn set_by(&self) -> uuid::Uuid {
        self.0.set_by
    }

    /// What it says, if it is `namespace`'s, and up to where whoever judges by it
    /// has to have applied each shard's log.
    ///
    /// # Errors
    /// Not this key's, not that namespace's, or not to be read by this version.
    pub fn open_namespace(
        &self,
        namespace: NamespaceId,
        key: &dyn NameKey,
    ) -> Result<(NamespaceRights, JudgedBy), RecordError> {
        self.open((b'N', namespace.0), key)
    }

    /// What it says, if it is `tenant`'s.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_tenant(
        &self,
        tenant: OrgId,
        key: &dyn NameKey,
    ) -> Result<TenantRights, RecordError> {
        self.open((b'T', tenant.0), key)
    }

    /// What it says, if it is `tenant`'s identity providers.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_providers<T: serde::de::DeserializeOwned>(
        &self,
        tenant: OrgId,
        key: &dyn NameKey,
    ) -> Result<T, RecordError> {
        self.open((b'P', tenant.0), key)
    }

    /// What it says, if it is what `namespace` is called.
    ///
    /// # Errors
    /// As [`Self::open_namespace`].
    pub fn open_name(
        &self,
        namespace: NamespaceId,
        key: &dyn NameKey,
    ) -> Result<String, RecordError> {
        self.open((b'C', namespace.0), key)
    }

    /// The first byte tells a record from a list in a row, which is sealed under
    /// the same key.
    fn head((kind, id): (u8, uuid::Uuid)) -> Vec<u8> {
        let mut head = vec![kind, RECORD_VERSION];
        head.extend_from_slice(id.as_bytes());
        head
    }

    fn seal(
        whose: (u8, uuid::Uuid),
        what: &impl Serialize,
        set_by: uuid::Uuid,
        key: &dyn NameKey,
    ) -> Result<Self, RecordError> {
        // There may be keys in it. A buffer that grew would leave copies.
        let mut room = Vec::with_capacity(MAX_RECORD_BYTES + 1);
        room.extend(Self::head(whose));
        let text = postcard::to_extend(what, room).map(Zeroizing::new);
        let text = text.ok().filter(|text| text.len() <= MAX_RECORD_BYTES);
        let sealed = key.seal_rights(set_by, &text.ok_or(ListError::TooLarge)?)?;
        Ok(Self(SealedRights { set_by, sealed }))
    }

    fn open<T: serde::de::DeserializeOwned>(
        &self,
        whose: (u8, uuid::Uuid),
        key: &dyn NameKey,
    ) -> Result<T, RecordError> {
        let text = Zeroizing::new(key.open_rights(self.0.set_by, &self.0.sealed)?);
        let body = text.strip_prefix(Self::head(whose).as_slice());
        match body.map(postcard::take_from_bytes) {
            Some(Ok((what, []))) => Ok(what),
            _ => Err(ListError::Unreadable.into()),
        }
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
    pub fn and(&mut self, other: &Self) {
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
    /// In a rename under a lease of the file that has the new name (ADR-042 §9.1 L5): that
    /// file. If another one has the name by now, or none, the change does nothing.
    #[serde(skip)]
    pub over: Option<CompositionId>,
    /// When it was asked for, in milliseconds since 1970: what ends with it is over since then.
    /// In a Create it is there only if the time that is in there already is too early.
    #[serde(skip)]
    pub at_ms: Option<u64>,
    /// In a removal: the file loses its name, and its row stays with all that it references
    /// (ADR-010, T3). If the change has no name, it is about the object with the file's id.
    #[serde(skip)]
    pub stays: bool,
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
        if let Some(over) = self.over {
            payload.push(NOTE_OVER);
            payload.extend_from_slice(over.0.as_bytes());
        }
        if let Some(at_ms) = self.at_ms {
            payload.push(NOTE_AT);
            payload.extend_from_slice(&at_ms.to_le_bytes());
        }
        if self.stays {
            payload.push(NOTE_STAYS);
        }
        payload.push(NOTE_VERSION);
        payload.extend_from_slice(&note);
        Ok(())
    }

    /// What is behind the rest of a payload. Nothing says nothing.
    pub(crate) fn read(rest: &[u8]) -> Result<Self, UnknownNote> {
        match rest.split_first() {
            None => Ok(Self::default()),
            Some((&NOTE_OVER, rest)) => {
                let (over, rest) = rest.split_first_chunk().ok_or(UnknownNote)?;
                let mut note = Self::read(rest)?;
                let over = CompositionId(uuid::Uuid::from_bytes(*over));
                // Once, and before a note.
                if rest.is_empty() || note.over.replace(over).is_some() {
                    return Err(UnknownNote);
                }
                Ok(note)
            }
            Some((&NOTE_AT, rest)) => {
                let (at_ms, rest) = rest.split_first_chunk().ok_or(UnknownNote)?;
                let mut note = Self::read(rest)?;
                if rest.is_empty() || note.at_ms.replace(u64::from_le_bytes(*at_ms)).is_some() {
                    return Err(UnknownNote);
                }
                Ok(note)
            }
            Some((&NOTE_STAYS, rest)) => {
                let mut note = Self::read(rest)?;
                if rest.is_empty() || std::mem::replace(&mut note.stays, true) {
                    return Err(UnknownNote);
                }
                Ok(note)
            }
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
    fn a_record_is_read_as_its_own_ones_only() {
        let (one, other) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let rights = NamespaceRights {
            list: vec![entry(true)],
            policy: None,
        };
        let seen = JudgedBy::of([(ShardId(one), SequenceNumber(7))]);
        let ns = NamespaceId(one);
        let sealed = SealedRecord::of_namespace(ns, &rights, &seen, other, &key()).unwrap();
        assert_eq!(sealed.set_by(), other);
        assert_eq!(sealed.open_namespace(ns, &key()), Ok((rights, seen)));

        let unreadable = Err(RecordError::List(ListError::Unreadable));
        assert_eq!(
            sealed.open_namespace(NamespaceId(other), &key()),
            unreadable
        );
        // The same id is a namespace's and a tenant's.
        let as_tenant = sealed.open_tenant(OrgId(one), &key());
        assert_eq!(as_tenant, Err(RecordError::List(ListError::Unreadable)));
        let settings = TenantRights::default();
        let tenant = SealedRecord::of_tenant(OrgId(one), &settings, other, &key()).unwrap();
        assert_eq!(tenant.open_tenant(OrgId(one), &key()), Ok(settings));
        assert_eq!(tenant.open_namespace(NamespaceId(one), &key()), unreadable);
        // Nor are its settings its identity providers, or another tenant's these.
        let who = "providers".to_owned();
        let sealed_who = SealedRecord::of_providers(OrgId(one), &who, other, &key()).unwrap();
        let read = |tenant| sealed_who.open_providers::<String>(OrgId(tenant), &key());
        assert_eq!(read(one), Ok(who));
        assert_eq!(read(other), Err(RecordError::List(ListError::Unreadable)));
        let nobody = TenantRights::default();
        let nobody = SealedRecord::of_providers(OrgId(one), &nobody, other, &key()).unwrap();
        let as_settings = nobody.open_tenant(OrgId(one), &key());
        assert_eq!(as_settings, Err(RecordError::List(ListError::Unreadable)));
        // Nor is one of these a service, or the other way round.
        let unread = Err::<String, _>(RecordError::List(ListError::Unreadable));
        assert_eq!(sealed_who.open_service(OrgId(one), &key()), unread);
        let service = "service".to_owned();
        let service = SealedRecord::of_service(OrgId(one), &service, other, &key()).unwrap();
        assert_eq!(service.open_providers(OrgId(one), &key()), unread);
        assert_eq!(service.open_service(OrgId(other), &key()), unread);
        let read = service.open_service::<String>(OrgId(one), &key());
        assert_eq!(read.as_deref(), Ok("service"));
        // Nor is what one upload is about that of another, or a note of rights.
        let by = Identity {
            issuer: "i".into(),
            subject: "s".into(),
            groups: Vec::new().into(),
        };
        let about = SealedRecord::of_upload(one, "a name", Some(&by), &key()).unwrap();
        let opened = about.open_upload(one, &key()).unwrap();
        assert_eq!(opened, ("a name".into(), Some(("i".into(), "s".into()))));
        let unread = Err(RecordError::List(ListError::Unreadable));
        assert_eq!(about.open_note(one, &key()), unread);
        assert!(about.open_upload(other, &key()).is_err());
        let note = RightsNote {
            list: Some(StoredList::of(&[entry(true)]).unwrap()),
            ..RightsNote::default()
        };
        let sealed = SealedRecord::of_note(one, &note, &key()).unwrap();
        assert_eq!(sealed.open_note(one, &key()), Ok(note));
        assert!(sealed.open_note(other, &key()).is_err());
        assert!(sealed.open_upload(one, &key()).is_err());
        // Nor is a list of a row a record, though the key opens it.
        let row = SealedRights::seal(&StoredList::of(&[]).unwrap(), other, &key()).unwrap();
        let row = SealedRecord(row).open_namespace(NamespaceId(one), &key());
        assert_eq!(row, unreadable);

        let another_key = crate::naming::testing::key_from([1; 32]);
        let refused = sealed.open_namespace(NamespaceId(one), &another_key);
        assert!(matches!(refused, Err(RecordError::Key(_))), "{refused:?}");
        // It does not say in the control plane's log whom it names.
        assert!(!format!("{sealed:?}").contains("Every"));
    }

    #[test]
    fn a_record_has_a_limit() {
        let mut long = entry(true);
        long.who = Who::Group {
            issuer: "i".into(),
            name: "g".repeat(MAX_RECORD_BYTES),
        };
        let settings = TenantRights {
            who_makes_namespaces: vec![long],
            new_namespace: vec![],
        };
        let id = uuid::Uuid::from_u128(1);
        let refused = SealedRecord::of_tenant(OrgId(id), &settings, id, &key());
        assert_eq!(refused, Err(RecordError::List(ListError::TooLarge)));
    }

    #[test]
    fn a_note_that_is_not_known_is_not_nothing() {
        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let at = SequenceNumber;
        let note = RightsNote {
            list: Some(StoredList::of(&[entry(true)]).unwrap()),
            replaces: None,
            judged_by: JudgedBy::of([(shard(2), at(5)), (shard(1), at(9)), (shard(2), at(3))]),
            over: Some(CompositionId(uuid::Uuid::from_u128(7))),
            at_ms: Some(1_700_000_000_000),
            stays: true,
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
        bytes.pop();
        bytes[0] = NOTE_STAYS + 1;
        assert_eq!(RightsNote::read(&bytes), Err(UnknownNote));
        // One that says a thing twice, or has nothing behind it.
        for bytes in [
            &[NOTE_STAYS][..],
            &[&[NOTE_AT][..], &[0; 8]].concat(),
            &[&[NOTE_STAYS, NOTE_STAYS], &bytes[bytes.len() - 1..]].concat(),
        ] {
            assert_eq!(RightsNote::read(bytes), Err(UnknownNote));
        }
    }
}
