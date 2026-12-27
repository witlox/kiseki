//! Up to where the log says something about a name (ADR-059 D7).
//!
//! Each change waits until its node has applied all that was acknowledged about
//! its name and the directories above it. If that were the log's tip, it would
//! wait for everybody's writes. The names are sealed, so the log goes by keys.

use std::collections::HashMap;

use crate::delta::Delta;

/// The last entries, by the names that they are about.
///
/// A creation that came as an intent ([`crate::intent::WriteIntent`]) is about the
/// name that its key stands for. Any other entry counts for every name: what is said
/// about a renamed file goes by the key of its first name (ADR-047), a new version of
/// it included, and a shard's cut or join is about all of them.
///
/// It is not in the snapshot: after one is installed, all that it has counts for
/// every name.
#[derive(Debug, Default)]
pub(crate) struct LastAbout {
    every_name: u64,
    by_key: HashMap<[u8; 32], u64>,
}

impl LastAbout {
    /// All up to `tip` counts for every name.
    pub(crate) fn up_to(tip: u64) -> Self {
        Self {
            every_name: tip,
            by_key: HashMap::new(),
        }
    }

    /// The entry at `at` counts for every name.
    pub(crate) fn entry(&mut self, at: u64) {
        self.every_name = at;
    }

    /// The entry at `at` is only about the name that has `key`.
    pub(crate) fn created(&mut self, key: [u8; 32], at: u64) {
        self.by_key.insert(key, at);
    }

    /// `pruned` left the log, since every node has applied it.
    pub(crate) fn forget<'a>(&mut self, pruned: impl IntoIterator<Item = &'a Delta>) {
        for delta in pruned {
            let (key, at) = (&delta.header.hashed_key, delta.header.sequence.0);
            if self.by_key.get(key) == Some(&at) {
                self.by_key.remove(key);
            }
            // A node that has not applied it after all waits.
            self.every_name = self.every_name.max(at);
        }
    }

    /// Whoever has applied this much has all about `keys`.
    pub(crate) fn of(&self, keys: &[[u8; 32]]) -> u64 {
        let about = keys.iter().filter_map(|key| self.by_key.get(key));
        about.copied().fold(self.every_name, u64::max)
    }
}
