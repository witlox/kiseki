//! What has a name and what is above it, from one instant (ADR-059 D7).

use kiseki_common::ids::{CompositionId, NamespaceId, ShardId};
use kiseki_common::rights::Entry;

use crate::composition::{Composition, CompositionStore};
use crate::error::CompositionError;
use crate::naming::{NameKey, NameToken, SealedName};
use crate::persistent::{NamedRows, PersistentStoreError};
use crate::pinned::PinnedView;
use crate::rights::JudgedBy;

/// What has a name.
#[derive(Clone, Debug)]
pub struct There {
    /// Which file.
    pub file: CompositionId,
    /// Its row.
    pub object: Composition,
    /// Its rights list. `None`: it is from before there were any (ADR-059 D5).
    pub list: Option<Vec<Entry>>,
}

/// All that a request about a name is judged by, but for the namespace's own
/// rights. No list is from another instant than the row that it lets somebody see.
#[derive(Clone, Debug)]
pub struct Look {
    /// The name that was looked at.
    pub name: String,
    /// What has the name.
    pub there: Option<There>,
    /// The directories above it that somebody made, from the top, with their names.
    /// A file that has such a name is none.
    pub directories: Vec<(String, There)>,
    /// Up to where each shard of the namespace is applied in it: what a change that
    /// is judged by this look has seen (ADR-059 D7).
    pub seen: JudgedBy,
}

/// All that a listing is judged by, likewise.
#[derive(Clone, Debug)]
pub struct Below {
    /// What the names begin with.
    pub prefix: String,
    /// The directories above, as [`Look::directories`]: the one that is listed, if
    /// somebody made it, is the last.
    pub directories: Vec<(String, There)>,
    /// All whose name begins with it, by their names in their order. Only what is a
    /// directory comes with its list: it alone decides what a listing shows.
    pub things: Vec<(String, There)>,
}

/// What came of a look.
#[derive(Clone, Debug)]
pub enum Looked<T = Look> {
    /// Everything that whoever wrote one of the rows had seen is here.
    All(Box<T>),
    /// This node has to apply this first, and then to look again. Nothing that
    /// it has may be judged by or shown.
    Behind(JudgedBy),
}

/// The bytes that a name can have, its directories included. Each of them costs a
/// look.
pub const LONGEST_NAME: usize = 4096;

/// The names of the directories above `name`, from the top, whether somebody made
/// them or not. The namespace's root has no name.
pub fn names_above(name: &str) -> impl Iterator<Item = &str> {
    let above = name.match_indices('/').map(|(at, _)| &name[..at]);
    above.filter(|dir| !dir.is_empty())
}

fn there(
    (file, object): (CompositionId, Composition),
    key: &dyn NameKey,
) -> Result<There, CompositionError> {
    let list = object.node.rights.as_ref().map(|sealed| {
        let list = sealed.open(key)?.entries();
        list.map_err(|e| CompositionError::Storage(e.to_string()))
    });
    let list = list.transpose()?;
    Ok(There { file, object, list })
}

impl CompositionStore {
    /// Look at `name` in `ns`, and at what is above it. `seen` is what whoever set
    /// the namespace's own rights had seen, and `shards` are all that it has.
    ///
    /// # Errors
    /// `NameTooLong`: nothing can have the name.
    /// `Storage` on backend failure, or if a list cannot be read: it could be one
    /// that denies. `NameKeyMismatch` and `Name` if `key` is not the right one.
    pub fn look(
        &self,
        ns: NamespaceId,
        name: &str,
        seen: &JudgedBy,
        shards: &[ShardId],
        key: &dyn NameKey,
    ) -> Result<Looked, CompositionError> {
        self.look_in(ns, name, key, |tokens| {
            self.storage.rows_named(ns, tokens, seen, shards)
        })
    }

    /// The same by a pin: at what was there then, judged as [`Self::look`] says, by a list
    /// of now that `seen` belongs to. [`Looked::Behind`]: the pin has not got it, and never
    /// will.
    ///
    /// # Errors
    /// As [`Self::look`].
    pub fn look_pinned(
        &self,
        pin: &PinnedView,
        ns: NamespaceId,
        name: &str,
        seen: &JudgedBy,
        key: &dyn NameKey,
    ) -> Result<Looked, CompositionError> {
        self.look_in(ns, name, key, |tokens| pin.rows_named(ns, tokens, seen))
    }

    fn look_in(
        &self,
        ns: NamespaceId,
        name: &str,
        key: &dyn NameKey,
        rows_named: impl FnOnce(&[NameToken]) -> Result<NamedRows, PersistentStoreError>,
    ) -> Result<Looked, CompositionError> {
        if name.len() > LONGEST_NAME {
            return Err(CompositionError::NameTooLong);
        }
        self.check_name_key(ns, key, false)?;
        let names: Vec<&str> = names_above(name).chain([name]).collect();
        let tokens: Vec<_> = names.iter().map(|name| key.token(ns, name)).collect();
        let NamedRows { rows, behind, seen } = rows_named(&tokens)?;
        if behind != JudgedBy::default() {
            return Ok(Looked::Behind(behind));
        }
        let mut rows = names.into_iter().zip(rows);
        let last = rows.next_back().and_then(|(_, row)| row);
        let mut directories = Vec::new();
        for (name, row) in rows {
            if let Some(row) = row.filter(|(_, object)| object.node.is_directory()) {
                directories.push((name.to_owned(), there(row, key)?));
            }
        }
        Ok(Looked::All(Box::new(Look {
            name: name.to_owned(),
            there: last.map(|row| there(row, key)).transpose()?,
            directories,
            seen,
        })))
    }

    /// Look at everything whose name begins with `prefix`, and at the directories
    /// above that. The rest as for [`Self::look`].
    ///
    /// # Errors
    /// As [`Self::look`].
    pub fn look_below(
        &self,
        ns: NamespaceId,
        prefix: &str,
        seen: &JudgedBy,
        shards: &[ShardId],
        key: &dyn NameKey,
    ) -> Result<Looked<Below>, CompositionError> {
        self.look_below_in(ns, prefix, key, |wanted| {
            self.storage.rows_wanted(ns, wanted, seen, shards)
        })
    }

    /// The same by a pin, as [`Self::look_pinned`].
    ///
    /// # Errors
    /// As [`Self::look`].
    pub fn look_below_pinned(
        &self,
        pin: &PinnedView,
        ns: NamespaceId,
        prefix: &str,
        seen: &JudgedBy,
        key: &dyn NameKey,
    ) -> Result<Looked<Below>, CompositionError> {
        self.look_below_in(ns, prefix, key, |wanted| pin.rows_wanted(ns, wanted, seen))
    }

    fn look_below_in(
        &self,
        ns: NamespaceId,
        prefix: &str,
        key: &dyn NameKey,
        rows_wanted: impl FnOnce(
            &mut dyn FnMut(SealedName) -> bool,
        ) -> Result<NamedRows, PersistentStoreError>,
    ) -> Result<Looked<Below>, CompositionError> {
        if prefix.len() > LONGEST_NAME {
            return Err(CompositionError::NameTooLong);
        }
        self.check_name_key(ns, key, false)?;
        // Tokens carry no order or prefix, so every name is opened.
        let above: Vec<&str> = names_above(prefix).collect();
        let mut names = Vec::new();
        let mut unread = None;
        let mut wanted = |sealed| match key.open(&sealed) {
            Ok(name) if name.starts_with(prefix) || above.contains(&name.as_str()) => {
                names.push(name);
                true
            }
            Ok(_) => false,
            Err(e) => {
                unread.get_or_insert(e);
                false
            }
        };
        let found = rows_wanted(&mut wanted)?;
        if let Some(e) = unread {
            return Err(e.into());
        }
        let NamedRows { rows, behind, .. } = found;
        if behind != JudgedBy::default() {
            return Ok(Looked::Behind(behind));
        }
        let (mut directories, mut things) = (Vec::new(), Vec::new());
        for (name, row) in names.into_iter().zip(rows.into_iter().flatten()) {
            let is_below = name.starts_with(prefix);
            if row.1.node.is_directory() {
                let directory = (name, there(row, key)?);
                if is_below {
                    things.push(directory);
                } else {
                    directories.push(directory);
                }
            } else if is_below {
                let (file, object) = row;
                let list = None;
                things.push((name, There { file, object, list }));
            }
        }
        // Each of those above begins with the one before it.
        directories.sort_by(|a: &(String, There), b| a.0.cmp(&b.0));
        things.sort_by(|a: &(String, There), b| a.0.cmp(&b.0));
        Ok(Looked::All(Box::new(Below {
            prefix: prefix.to_owned(),
            directories,
            things,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::names_above;

    #[test]
    fn a_name_has_the_directories_above_it() {
        let all = |name| names_above(name).collect::<Vec<_>>();
        assert_eq!(all("f"), [""; 0]);
        assert_eq!(all("a/b/c"), ["a", "a/b"]);
        // S3 takes such keys.
        assert_eq!(all("/a//b/"), ["/a", "/a/", "/a//b"]);
    }
}
