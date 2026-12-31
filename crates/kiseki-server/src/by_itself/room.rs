//! What a node says before a shard is split that nobody asked to be split (ADR-033 §3b).

use std::path::PathBuf;
use std::sync::Arc;

use kiseki_common::ids::NamespaceId;
use kiseki_composition::composition::CompositionStore;

use crate::system_disk::{compute_capacity, NodeMetadataCapacity};

/// What a node answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Says {
    /// Whether it has room for one more shard.
    pub(crate) room: bool,
    /// Which of the namespaces it knows as file systems. Also those of which it cannot tell.
    pub(crate) as_files: Vec<NamespaceId>,
}

/// What a node needs for that.
#[derive(Clone)]
pub(crate) struct Room {
    pub(crate) compositions: Arc<CompositionStore>,
    /// Where a shard's files go: its log, and the writes that wait for it.
    pub(crate) dirs: Vec<PathBuf>,
    /// The soft limit of the system disk (`I-SF2`), in percent.
    pub(crate) soft_pct: u8,
}

impl Room {
    pub(crate) async fn says(&self, mut of: Vec<NamespaceId>) -> Says {
        let here = self.clone();
        // It runs `df`, and reads the store.
        let says = tokio::task::spawn_blocking(move || {
            of.retain(|ns| here.compositions.used_as_files(*ns).unwrap_or(true));
            Says {
                room: here.has_room(),
                as_files: of,
            }
        });
        // No room, if it panics.
        says.await.unwrap_or_default()
    }

    fn has_room(&self) -> bool {
        let mut dirs = self.dirs.iter();
        dirs.all(|dir| is_below(&compute_capacity(dir, self.soft_pct, 100)))
    }
}

/// A disk that does not say how full it is counts as one that has room.
fn is_below(disk: &NodeMetadataCapacity) -> bool {
    disk.total_bytes == 0 || disk.used_bytes < disk.soft_limit_bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(dirs: Vec<PathBuf>, soft_pct: u8) -> Room {
        Room {
            compositions: Arc::new(CompositionStore::new()),
            dirs,
            soft_pct,
        }
    }

    #[tokio::test]
    async fn a_node_says_no_when_one_of_its_disks_is_at_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let of = NamespaceId(uuid::Uuid::from_u128(1));
        let says = |dirs, pct| async move { room(dirs, pct).says(vec![of]).await };
        let here = dir.path().to_path_buf();
        let yes = Says {
            room: true,
            as_files: vec![],
        };
        assert_eq!(says(vec![here.clone()], 100).await, yes);
        assert_eq!(says(vec![], 0).await, yes);
        assert!(!says(vec![here.clone()], 0).await.room);
        assert!(!says(vec!["/dev/shm".into(), here], 0).await.room);
        // It does not say how full it is.
        assert!(says(vec!["/not/there".into()], 0).await.room);
    }
}
