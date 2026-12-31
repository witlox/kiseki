//! What the disk still has of shards that are not open here (ADR-003 Rev 3, "The counts").
//!
//! To close a shard leaves its files: a Raft log, a snapshot, and the writes that waited. They can be
//! sealed under a system key that is being retired.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kiseki_common::ids::ShardId;

use super::RaftShardStore;

/// The files and directories of one shard.
pub type Leftovers = BTreeMap<uuid::Uuid, Vec<PathBuf>>;

/// The shard whose file in the directory of the Raft logs has this name.
fn shard_of(name: &str) -> Option<uuid::Uuid> {
    let rest = name.strip_prefix("shard-")?;
    let id = rest.split_once('.').map_or(rest, |(id, _)| id);
    uuid::Uuid::try_parse(id).ok()
}

/// What is in `dir`. Nothing if there is no such directory.
fn names_in(dir: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let named = entries.map(|entry| {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        Ok((name, entry.path()))
    });
    named.collect()
}

impl RaftShardStore {
    /// The files of all shards that are not open here. Those of one that is being opened are
    /// among them until it is.
    ///
    /// # Errors
    /// A directory cannot be read.
    pub fn leftovers(&self) -> std::io::Result<Leftovers> {
        let Some(dir) = &self.data_dir else {
            return Ok(Leftovers::new());
        };
        let raft = names_in(&dir.join("raft"))?.into_iter();
        let raft = raft.filter_map(|(name, path)| Some((shard_of(&name)?, path)));
        let intents = names_in(self.intent_store_base.as_ref().unwrap_or(dir))?;
        let mut found = Leftovers::new();
        for (shard, path) in raft {
            found.entry(shard).or_default().push(path);
        }
        for (name, path) in intents {
            let Ok(shard) = uuid::Uuid::try_parse(&name) else {
                continue;
            };
            // Something else could have such a name.
            let inside = if path.is_dir() {
                names_in(&path)?
            } else {
                Vec::new()
            };
            if inside.iter().any(|(name, _)| name.starts_with("intents")) {
                found.entry(shard).or_default().push(path);
            }
        }
        // Asked afterwards, so one that was opened meanwhile is not among them.
        found.retain(|shard, _| !self.has_shard(ShardId(*shard)));
        Ok(found)
    }

    /// Deletes the files of a shard that is not open here. Only for one whose id nobody uses again,
    /// and only by whoever opens the shards: one that is opened meanwhile would lose its files.
    ///
    /// # Errors
    /// Not all of them are gone, or the shard is open, or its Raft group is still at work.
    pub fn remove_leftovers(&self, shard: ShardId) -> std::io::Result<()> {
        if self.has_shard(shard) {
            let why = format!("shard {} is open", shard.0);
            return Err(std::io::Error::other(why));
        }
        if !self.has_ended(shard) {
            let why = format!("the Raft group of shard {} still writes", shard.0);
            return Err(std::io::Error::other(why));
        }
        for path in self.leftovers()?.remove(&shard.0).into_iter().flatten() {
            if path.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shard::ShardConfig;
    use kiseki_common::ids::{NodeId, OrgId};

    #[test]
    fn a_name_says_whose_it_is() {
        let id = uuid::Uuid::from_u128(7);
        for name in ["", ".snapshot", ".fenced", ".snapshot.tmp"] {
            assert_eq!(shard_of(&format!("shard-{id}{name}")), Some(id));
        }
        for name in ["shard-7", "audit.snapshot", "log", &id.to_string()] {
            assert_eq!(shard_of(name), None, "{name}");
        }
    }

    fn opened(dir: &Path, elsewhere: Option<&Path>, shards: &[u128]) -> RaftShardStore {
        let mut store = RaftShardStore::new(1, BTreeMap::new(), Some(dir.into()));
        if let Some(base) = elsewhere {
            store = store.with_intent_store_base(base.into());
        }
        for shard in shards {
            let shard = ShardId(uuid::Uuid::from_u128(*shard));
            let config = ShardConfig::default();
            store.create_shard(shard, OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
        }
        store
    }

    /// A disk that has no room for the new shard of a split is no reason to end the server: it is
    /// told, nothing stays open, and the next try can work.
    #[test]
    fn a_child_that_cannot_be_opened_is_told_and_can_be_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = opened(dir.path(), None, &[1]);
        let [parent, child] = [1, 2].map(|n| ShardId(uuid::Uuid::from_u128(n)));
        let open = || store.create_child_shard(child, OrgId(uuid::Uuid::nil()), parent, None);
        let intents = dir.path().join(child.0.to_string());
        let log = dir.path().join("raft").join(format!("shard-{}", child.0));
        for in_the_way in [log, intents] {
            // A file where its directory should be.
            std::fs::write(&in_the_way, b"").unwrap();
            for _ in 0..2 {
                assert!(open().is_err(), "{in_the_way:?}");
                assert!(!store.has_shard(child));
            }
            std::fs::remove_file(&in_the_way).unwrap();
        }
        open().unwrap();
        assert!(store.has_shard(child));
    }

    /// The files of a closed shard are found and deleted, and nobody else's.
    #[test]
    fn only_the_files_of_a_closed_shard_go() {
        let elsewhere = tempfile::tempdir().unwrap();
        for base in [None, Some(elsewhere.path())] {
            let dir = tempfile::tempdir().unwrap();
            let raft = dir.path().join("raft");
            let intents = base.unwrap_or(dir.path());
            let id = uuid::Uuid::from_u128;
            let foreign = intents.join(id(5).to_string());
            std::fs::create_dir_all(foreign.join("something")).unwrap();

            let store = opened(dir.path(), base, &[1, 2]);
            assert_eq!(store.leftovers().unwrap(), Leftovers::new());
            assert!(store.remove_leftovers(ShardId(id(2))).is_err());
            store.retire_shard(ShardId(id(2)));
            std::fs::write(raft.join(format!("shard-{}.snapshot", id(2))), b"old").unwrap();
            std::fs::write(raft.join("audit.snapshot"), b"another group").unwrap();

            let left = store.leftovers().unwrap();
            assert_eq!(left.keys().collect::<Vec<_>>(), [&id(2)]);
            let of_it = &left[&id(2)];
            assert!(
                of_it.contains(&raft.join(format!("shard-{}", id(2)))),
                "{of_it:?}"
            );
            assert!(of_it.contains(&raft.join(format!("shard-{}.snapshot", id(2)))));
            assert!(of_it.contains(&intents.join(id(2).to_string())));

            store.remove_leftovers(ShardId(id(2))).unwrap();
            assert_eq!(store.leftovers().unwrap(), Leftovers::new());
            store.remove_leftovers(ShardId(id(2))).unwrap();
            assert!(of_it.iter().all(|path| !path.exists()));
            assert!(foreign.join("something").exists());
            assert!(raft.join("audit.snapshot").exists());
            assert!(raft.join(format!("shard-{}", id(1))).exists());
            assert!(intents.join(id(1).to_string()).join("intents").exists());
        }
        // One without a disk has none.
        let store = RaftShardStore::new(1, BTreeMap::new(), None);
        assert_eq!(store.leftovers().unwrap(), Leftovers::new());
    }
}
